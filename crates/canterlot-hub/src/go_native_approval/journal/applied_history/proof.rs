use base64::{Engine as _, engine::general_purpose::STANDARD};
use canterlot_proto::{
    go_native_execution::valid_command,
    worker::v1::{GoPricing, command::Kind},
};
use prost::Message;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::go_native_approval::{Scope, reservation::OperationKey};

#[derive(Clone, Copy)]
pub struct AppliedHistoryRequest<'a> {
    pub scope: Scope,
    pub key: OperationKey<'a>,
    pub issuance: Uuid,
    pub start: Uuid,
    pub cj: Uuid,
    pub cj_through: u64,
    pub sj: Uuid,
    pub sj_hello_bound: u64,
    /// Для ограждения до IPC отдельного разреза SJ нет.
    pub sj_through: Option<u64>,
}

#[derive(Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct AppliedHistory {
    pub cj_head: i64,
    pub sj_head: i64,
    pub stored_seq: Option<i64>,
}

/// Чтение истории одной исходной выдачи. Пустой результат означает
/// недостаточное покрытие, конфликт или уже наблюдавшееся продвижение.
/// Проверяются обе текущие головы, в том числе позиции после разрезов.
///
/// Для будущего решения вызывающий держит в READ COMMITTED владельца,
/// машину, действующую строку credentials (FOR NO KEY UPDATE NOWAIT), затем
/// очередь и затронутые строки. Нужны также отсортированные try-замки
/// публикации стопов обоих журналов. Счётчики, если нужны, берут до очереди.
/// Под очередью курсоры не блокируются. Вызов только после всех ожиданий.
///
/// Вызывающий отдельно сверяет живые Control/Data и исходный билет, пробу,
/// nonce и ограждение, аттестованные границы и вид ответа, точную входную
/// квитанцию, назначение расхода, состояние ввода, слот и права владельца.
/// Проверка не разрешает ни передачу, ни повтор, ни расчёт. Все писатели,
/// которые могут подтвердить повтор без записи, должны поддерживать проверку.
pub async fn applied_history_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    request: AppliedHistoryRequest<'_>,
) -> Result<Option<AppliedHistory>, sqlx::Error> {
    let AppliedHistoryRequest {
        scope,
        key,
        issuance,
        start,
        cj,
        cj_through,
        sj,
        sj_hello_bound,
        sj_through,
    } = request;
    let cmd = key.command;
    let Some(Kind::GoNativeInput(native)) = cmd.kind.as_ref().filter(|_| valid_command(cmd)) else {
        return Ok(None);
    };
    let (Some(binding), Some(input)) = (&native.binding, &native.input) else {
        return Ok(None);
    };
    let (
        Ok(command_id),
        Ok(execution),
        Ok(input_id),
        Ok(generation),
        Ok(attempt),
        Ok(cj_bound),
        Ok(sj_hello),
        Ok(sj_bound),
    ) = (
        cmd.command_id.parse::<Uuid>(),
        cmd.execution_id.parse::<Uuid>(),
        input.input_id.parse::<Uuid>(),
        i64::try_from(cmd.execution_generation),
        i32::try_from(cmd.dispatch_attempt),
        i64::try_from(cj_through),
        i64::try_from(sj_hello_bound),
        i64::try_from(sj_through.unwrap_or(sj_hello_bound)),
    )
    else {
        return Ok(None);
    };
    if binding.pricing != GoPricing::Paid as i32
        || binding.target_machine_id != scope.machine.to_string()
        || binding.restore_generation != scope.restore.to_string()
        || input.conversation_id != key.conversation.to_string()
        || cj == sj
        || sj_bound < sj_hello
        || issuance.is_nil()
    {
        return Ok(None);
    }
    sqlx::query_as(
        "select cj.committed_seq as cj_head, sj.committed_seq as sj_head, stored.seq as stored_seq
           from go_native_reservations r
           join commands c on c.id=r.command_id
           join go_native_transfer_intents i on i.command_id=r.command_id
           join go_native_reservations s on s.execution_id=r.execution_id and s.start_anchor
           join commands sc on sc.id=s.command_id and sc.kind='go_native_start'
           join go_native_transfer_intents si on si.command_id=s.command_id
           join go_native_journal_facts a on a.command_id=s.command_id and a.fact='stored'
           join go_native_journal_facts o on o.command_id=s.command_id and o.fact='opened'
           join go_native_journal_facts t on t.command_id=s.command_id and t.fact='starting'
           join go_native_journal_facts n on n.command_id=s.command_id and n.fact='running'
           join machines m on m.id=r.machine_id and m.owner_id=r.owner_id
           join conversations chat on chat.id=r.conversation_id
           join queue_state q on q.conversation_id=r.conversation_id
           join executions e on e.id=r.execution_id
           join journal_cursors cj on cj.machine_id=r.machine_id and cj.journal_id=a.journal_id
           join journal_cursors sj on sj.machine_id=r.machine_id and sj.journal_id=n.journal_id
           left join go_native_journal_facts stored on stored.command_id=r.command_id and stored.fact='stored'
          where r.command_id=$1 and r.owner_id=$2 and r.machine_id=$3 and i.connection_id=$4
            and i.restore_generation=$5 and r.conversation_id=$6 and r.operation_id=$7
            and r.execution_id=$8 and r.execution_generation=$9 and r.input_id=$10
            and c.dispatch_attempt=$11 and i.dispatch_attempt=$11 and i.issuance_id=$12
            and c.kind='go_native_input' and c.delivery_state='native_reserved'
            and c.payload=jsonb_build_object('native_command',$13::text)
            and r.binding=$14 and i.source_profile_id::text=$15
            and not r.start_anchor and r.target_command_id is null
            and s.command_id=$16 and s.binding=r.binding and si.restore_generation=$5
            and si.source_profile_id=i.source_profile_id and si.dispatch_attempt=sc.dispatch_attempt
            and chat.trashed_at is null and not q.closed and not e.hibernate_requested and not e.fresh_fork
            and e.state='running' and e.outcome is null and e.retired_reason is null
            and not e.owner_stop_requested and e.owner_stop_input_seq is null
            and cj.kind='cj' and cj.journal_id=$17 and m.cj_journal_id=cj.journal_id
            and cj.execution_id is null and not cj.closed and not cj.discarded
            and cj.native_screen_floor<=a.seq and cj.native_screen_head=cj.committed_seq
            and a.seq<=$18 and cj.committed_seq>=$18
            and sj.kind='sj' and sj.journal_id=$19 and sj.execution_id=r.execution_id
            and o.journal_id=sj.journal_id and o.seq=1 and t.journal_id=sj.journal_id and t.seq=2
            and not sj.closed and not sj.discarded
            and sj.native_screen_floor=1 and sj.native_screen_head=sj.committed_seq
            and n.seq<=$20 and sj.committed_seq>=$21
            and (stored.command_id is null or (stored.journal_id=cj.journal_id
                 and stored.seq>a.seq and stored.seq<=$18))
            and exists(select 1 from installation where restore_generation=$5)
            and not exists(select 1 from journal_cursors other where other.execution_id=r.execution_id
                            and other.journal_id<>sj.journal_id)
            and not exists(select 1 from journal_losses l where l.journal_id in (cj.journal_id,sj.journal_id)
                            and (l.journal_id=sj.journal_id or l.machine_id<>r.machine_id
                                 or l.last_intact_seq<l.committed_seq))
            and not exists(select 1 from journal_stops where journal_id in (cj.journal_id,sj.journal_id))
            and not exists(select 1 from executions where conversation_id=r.conversation_id
                            and generation>r.execution_generation)
            and not exists(select 1 from go_native_reservations other
                            where other.execution_id=r.execution_id and other.binding<>r.binding)
            and not go_native_execution_conflicts(r.execution_id)
            and not exists(select 1 from go_chat_bindings where conversation_id=r.conversation_id)
            and not exists(select 1 from commands ctrl where ctrl.machine_id=r.machine_id
                            and ctrl.conversation_id=r.conversation_id and ctrl.execution_id=r.execution_id
                            and ctrl.execution_generation=r.execution_generation and (
                                ctrl.kind='stop_execution' or (ctrl.target_command_id=r.command_id
                                    and ctrl.kind in ('cancel_input','withdraw_input','interrupt')
                                    and ctrl.payload->>'target_dispatch_attempt'=c.dispatch_attempt::text)))
            and not exists(select 1 from go_native_journal_facts f
                            where f.command_id in (r.command_id,s.command_id)
                              and f.fact in ('rejected','unissued','disputed'))
            and not exists(select 1 from go_native_input_facts f where f.command_id=r.command_id)
            and not exists(select 1 from runs where input_command_id=r.command_id)
            and not exists(select 1 from inputs inp where inp.command_id=r.command_id and
                            (inp.transmitted_machine_ms is not null or inp.agent_confirmed_at is not null
                             or inp.agent_confirmed_machine_ms is not null))
            and not exists(
                select 1 from go_native_screened_records ev
                 where ev.command_id in (r.command_id,s.command_id)
                   and (ev.outcome<>'applied' or not (
                       (ev.command_id=s.command_id and (
                           (ev.class='stored' and ev.journal_id=a.journal_id and ev.seq=a.seq)
                           or (ev.class='opened' and ev.journal_id=o.journal_id and ev.seq=o.seq)
                           or (ev.class='state' and ev.journal_id=n.journal_id and ev.seq in (t.seq,n.seq))))
                       or (ev.command_id=r.command_id and ev.class='stored'
                           and stored.command_id is not null and ev.journal_id=stored.journal_id and ev.seq=stored.seq)
                   )))
            and 4=(select count(*) from go_native_screened_records ev
                    where ev.command_id=s.command_id and ev.outcome='applied')
            and (stored.command_id is null or exists(select 1 from go_native_screened_records ev
                  where ev.command_id=r.command_id and ev.journal_id=stored.journal_id
                    and ev.seq=stored.seq and ev.class='stored' and ev.outcome='applied'))",
    )
    .bind(command_id)
    .bind(scope.owner)
    .bind(scope.machine)
    .bind(scope.control)
    .bind(scope.restore)
    .bind(key.conversation)
    .bind(key.operation_id)
    .bind(execution)
    .bind(generation)
    .bind(input_id)
    .bind(attempt)
    .bind(issuance)
    .bind(STANDARD.encode(cmd.encode_to_vec()))
    .bind(binding.encode_to_vec())
    .bind(&binding.source_profile_id)
    .bind(start)
    .bind(cj)
    .bind(cj_bound)
    .bind(sj)
    .bind(sj_hello)
    .bind(sj_bound)
    .fetch_optional(&mut **tx)
    .await
}
