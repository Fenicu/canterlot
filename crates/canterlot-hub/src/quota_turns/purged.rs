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
    // Повторная выдача очищает отметки попытки, а префикс proven_unsent
    // не отступает при каждом повторном захвате. Для первой попытки годятся
    // свежий незахваченный слот или принятая квитанция отвода до передачи.
    // Квитанция ввода не покрывает отдельную команду вливания. У нативного
    // резерва до включения нативной доставки вообще нет пути выдачи.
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
                 and (
                   ($3 and c.delivery_state='native_reserved'
                       and c.dispatch_claimed_at is null and c.last_status is null
                       and c.last_status_rank=0 and c.stored_at is null
                       and c.machine_stored_at_ms is null and c.completed_at is null
                       and c.result is null)
                   or (c.kind='go_input' and b.command_id is not null and c.dispatch_attempt=1
                       and i.transmitted_machine_ms is null
                       and i.agent_confirmed_machine_ms is null
                       and i.agent_confirmed_at is null
                       and c.completed_at is null
                       and not exists (
                         select 1 from commands steer
                          where steer.target_command_id=c.id
                            and steer.kind in ('steer_input','go_steer','go_native_steer')
                       )
                       and (
                         (c.delivery_state='pending'
                          and c.dispatch_claimed_at is null and c.last_status is null
                          and c.last_status_rank=0 and c.stored_at is null
                          and c.machine_stored_at_ms is null and c.result is null
                          and i.state is not distinct from 'dispatched'
                          and q.run_slot='dispatching'
                          and q.run_slot_input_id is not distinct from i.id
                          and q.run_slot_attempt is not distinct from c.dispatch_attempt)
                         or (c.delivery_state='held'
                             and i.state is not distinct from 'queued'
                             and c.last_status_rank=3
                             and (c.last_status is not distinct from 'withdrawn'
                                  or c.last_status is not distinct from 'dispatch_deferred'))
                       ))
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
