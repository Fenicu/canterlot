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
    // Отвод ввода не покрывает вливание. Уборка до передачи гасит первую
    // попытку без захвата, в том числе после отказа транспорта. При повторном
    // захвате префикс может остаться равным единице, но виден сам захват.
    // Для Авто также исключаем нетронутый резерв и повторную выдачу
    // после непрерывно доказанных отказов. Проверяем сам захват, точный
    // слот либо завершённый локальный отказ и отсутствие встречных фактов.
    // После замка очереди новый снимок видит уже записанное намерение
    // и берёт из него профиль опроса независимо от смены привязки.
    sqlx::query(
        "with unresolved as (
            select a.subscription, a.account,
                   coalesce(n.source_profile_id,b.profile_id) as source_profile_id,
                   a.confirmed_source_pin_id, a.through_pin_id
              from quota_turn_assignments a
              join commands c on c.id=a.turn_id
              join queue_state q on q.conversation_id=a.conversation_id
              left join go_native_transfer_intents n on n.command_id=c.id
              left join inputs i on i.command_id=c.id
              left join go_command_bindings b on b.command_id=c.id
                and b.kind='go_input' and b.account=a.account
             where a.conversation_id=$1 and a.owner_id=$2 and a.billing='paid'
               and a.state in ('assigned','active','uncertain')
               and not (
                 a.state='assigned' and a.transmission_started_at is null
                 and (
                   (c.delivery_state='native_reserved' and n.command_id is null
                       and c.dispatch_claimed_at is null and c.last_status is null
                       and c.last_status_rank=0 and c.stored_at is null
                       and c.machine_stored_at_ms is null and c.completed_at is null
                       and c.result is null)
                   or (c.kind='go_input' and b.command_id is not null
                       and i.transmitted_machine_ms is null
                       and i.agent_confirmed_machine_ms is null
                       and i.agent_confirmed_at is null
                       and c.completed_at is null
                       and not exists (
                         select 1 from commands steer
                          where steer.target_command_id=c.id
                            and steer.kind in ('steer_input','go_steer','go_native_steer')
                            and (
                              steer.kind='go_steer'
                              and steer.conversation_id=c.conversation_id
                              and steer.machine_id=c.machine_id
                              and steer.dispatch_attempt=1 and steer.proven_unsent_through in (0,1)
                              and steer.dispatch_claimed_at is null and steer.stored_at is null
                              and steer.machine_stored_at_ms is null
                              and steer.delivery_state='completed' and steer.completed_at is not null
                              and steer.last_status_rank=3 and steer.last_status='dispatch_deferred'
                              and steer.result->>'reason' in ('steer_expired','execution_ended')
                              and exists (
                                select 1 from go_command_bindings sb
                                 where sb.command_id=steer.id and sb.kind='go_steer'
                                   and sb.account=b.account and sb.profile_id=b.profile_id
                                   and sb.execution_id is not null
                              )
                            ) is not true
                       )
                       and (c.dispatch_attempt=1 or (
                         c.dispatch_claimed_at is null and c.stored_at is null
                         and c.machine_stored_at_ms is null
                         and i.owner_id=a.owner_id and i.conversation_id=a.conversation_id
                         and c.conversation_id=a.conversation_id and b.conversation_id=a.conversation_id
                         and c.payload->>'input_id'=i.id::text
                         and c.payload->>'conversation_id'=i.conversation_id::text
                         and exists (select 1 from go_command_policies p where p.command_id=c.id
                                      and p.intent='auto' and p.owner_id=a.owner_id
                                      and p.conversation_id=a.conversation_id)
                         and not exists (select 1 from commands w where w.target_command_id=c.id
                                          and w.kind in ('withdraw_input','cancel_input')
                                          and (w.result ? 'refused' or
                                               (w.dispatch_claimed_at is not null
                                                and w.delivery_state<>'completed')))
                         and (
                           (c.dispatch_attempt=0 and c.execution_id is null and b.execution_id is null)
                           or (c.dispatch_attempt>1 and c.execution_id=b.execution_id
                               and c.execution_generation=b.execution_generation
                               and greatest(c.proven_unsent_through,i.quota_wake_no_transmit_through)
                                    >= c.dispatch_attempt-case when c.delivery_state='pending' then 1 else 0 end)
                         )
                       ) is true)
                       and (
                         (c.delivery_state='pending' and c.dispatch_attempt>0
                          and c.dispatch_claimed_at is null and c.last_status is null
                          and c.last_status_rank=0 and c.stored_at is null
                          and c.machine_stored_at_ms is null and c.result is null
                          and i.state is not distinct from 'dispatched'
                          and q.run_slot='dispatching'
                          and q.run_slot_input_id is not distinct from i.id
                          and q.run_slot_attempt is not distinct from c.dispatch_attempt)
                         or (c.delivery_state='held'
                             and i.state is not distinct from 'queued'
                             and (
                               (c.dispatch_attempt=0 and c.last_status_rank=0
                                and c.last_status is null and c.result is null)
                               or (c.dispatch_attempt=1 and c.last_status_rank=3
                                   and (c.last_status is not distinct from 'withdrawn'
                                        or c.last_status is not distinct from 'dispatch_deferred'))
                               or (c.dispatch_attempt>1 and c.last_status_rank=3
                                   and c.last_status is not distinct from 'dispatch_deferred'
                                   and c.result->>'reason' is not distinct from 'score_not_positive')
                             ))
                       ))
                 )
               )
             order by a.turn_id for update of a
         )
         insert into go_purged_paid_workload
            (owner_id, subscription, account, source_profile_id,
             confirmed_source_pin_id, through_pin_id, unresolved_paid)
         select $2, subscription, account, source_profile_id,
                confirmed_source_pin_id, through_pin_id, count(*)
           from unresolved
          group by subscription, account, source_profile_id, confirmed_source_pin_id, through_pin_id
         on conflict (owner_id, subscription, account, source_profile_id,
                      confirmed_source_pin_id, through_pin_id)
         do update set unresolved_paid=go_purged_paid_workload.unresolved_paid
                                      + excluded.unresolved_paid",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .execute(conn)
    .await?;
    Ok(())
}
