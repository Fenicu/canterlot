//! Наблюдения за неизменяемой командой. Квитанция не меняет ни назначение,
//! ни право на отправку. Отзыв разрешения не стирает факты прошлой выдачи.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use canterlot_proto::{
    go_native_execution::valid_command,
    worker::v1::{Command, JournalRecords, command::Kind, record_body::Body},
};
use prost::Message;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

/// Запоминаем только уже зафиксированные выдачи до первого ожидания
/// курсора и очереди. Повтор транзакции не должен узаконить ранний факт.
/// Само свидетельство перепроверяется под замком очереди.
pub(crate) async fn visible_intents(
    pool: &PgPool,
    machine: Uuid,
    batch: &JournalRecords,
) -> Result<Vec<Uuid>, sqlx::Error> {
    let mut commands = Vec::new();
    let mut opened = None;
    for record in &batch.records {
        let id = match record.body.as_ref().and_then(|b| b.body.as_ref()) {
            Some(Body::CommandStored(f)) => &f.command_id,
            Some(Body::CommandRejected(f)) => &f.command_id,
            Some(Body::TransmissionStarted(f)) => &f.command_id,
            Some(Body::InputAccepted(f)) => &f.command_id,
            Some(Body::AcceptanceUnconfirmed(f)) => &f.command_id,
            Some(Body::InputRejected(f)) => &f.command_id,
            Some(Body::CancelWon(f)) => &f.command_id,
            Some(Body::CancelLost(f)) => &f.command_id,
            Some(Body::InputWithdrawn(f)) => &f.command_id,
            Some(Body::WithdrawRefused(f)) => &f.command_id,
            Some(Body::RunFinished(f)) => &f.input_command_id,
            Some(Body::CompactionStatus(f)) => &f.command_id,
            Some(Body::JournalOpened(f)) if record.seq == 1 => {
                opened = f.execution_id.parse::<Uuid>().ok();
                continue;
            }
            _ => continue,
        };
        if let Ok(id) = id.parse::<Uuid>() {
            commands.push(id);
        }
    }
    if commands.is_empty() && opened.is_none() {
        return Ok(Vec::new());
    }
    sqlx::query_scalar(
        "select i.issuance_id from go_native_reservations r
           join go_native_transfer_intents i using(command_id)
          where r.machine_id=$1 and (r.command_id=any($2) or (r.start_anchor and r.execution_id=$3))",
    )
    .bind(machine)
    .bind(&commands)
    .bind(opened)
    .fetch_all(pool)
    .await
}

#[derive(Clone, Copy)]
pub(crate) struct Position<'a> {
    pub journal: Uuid,
    pub seq: i64,
    pub intents: &'a [Uuid],
}

/// При несовпадении последней записи доверяем только позиции в курсоре.
/// Не применяем новое тело и не используем из него даже адрес команды.
pub(crate) async fn dispute(
    conn: &mut PgConnection,
    machine: Uuid,
    journal: Uuid,
    seq: i64,
) -> Result<(), sqlx::Error> {
    let command: Option<Uuid> = sqlx::query_scalar(
        "select x.command_id from (
            select f.command_id from go_native_journal_facts f
             where f.journal_id=$1 and f.seq=$2 and f.fact<>'disputed'
            union
            select f.command_id from go_native_input_facts f
             where f.journal_id=$1 and f.seq=$2
         ) x
           join go_native_reservations r on r.command_id=x.command_id
           join queue_state q on q.conversation_id=r.conversation_id
          where r.machine_id=$3
          order by x.command_id
          limit 1
          for update of q",
    )
    .bind(journal)
    .bind(seq)
    .bind(machine)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(command) = command {
        sqlx::query(
            "insert into go_native_journal_facts(command_id,fact,journal_id,seq)
             values($1,'disputed',$2,$3) on conflict (command_id,fact) do nothing",
        )
        .bind(command)
        .bind(journal)
        .bind(seq)
        .execute(conn)
        .await?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) enum Receipt {
    Stored,
    Rejected,
}

#[derive(sqlx::FromRow)]
pub(super) struct Reserved {
    conversation_id: Uuid,
    execution_id: Uuid,
    execution_generation: i64,
    kind: String,
    envelope: String,
    binding: Vec<u8>,
    input_id: Option<Uuid>,
    issuance_id: Option<Uuid>,
    source_profile_id: Option<Uuid>,
    restore_generation: Option<Uuid>,
}

impl Reserved {
    pub(super) fn matches(&self, id: Uuid, machine: Uuid, attempt: i32) -> bool {
        let Some(command) = STANDARD
            .decode(&self.envelope)
            .ok()
            .and_then(|bytes| Command::decode(bytes.as_slice()).ok())
        else {
            return false;
        };
        if !valid_command(&command)
            || command.command_id != id.to_string()
            || command.execution_id != self.execution_id.to_string()
            || command.execution_generation != self.execution_generation as u64
            || command.dispatch_attempt != attempt as u32
        {
            return false;
        }
        let conversation = self.conversation_id.to_string();
        let binding = match (self.kind.as_str(), command.kind.as_ref()) {
            ("go_native_start", Some(Kind::GoNativeStart(body)))
                if self.input_id.is_none()
                    && body
                        .start
                        .as_ref()
                        .is_some_and(|s| s.conversation_id == conversation) =>
            {
                body.binding.as_ref()
            }
            ("go_native_input", Some(Kind::GoNativeInput(body)))
                if body.input.as_ref().is_some_and(|i| {
                    i.conversation_id == conversation
                        && self.input_id.is_some_and(|id| i.input_id == id.to_string())
                }) =>
            {
                body.binding.as_ref()
            }
            ("go_native_compact", Some(Kind::GoNativeCompact(body))) if self.input_id.is_none() => {
                body.binding.as_ref()
            }
            // Для вливания исходная выдача пока не предусмотрена.
            _ => return false,
        };
        binding.is_some_and(|b| {
            b.encode_to_vec() == self.binding
                && b.target_machine_id == machine.to_string()
                && self
                    .source_profile_id
                    .is_none_or(|id| b.source_profile_id == id.to_string())
                && self
                    .restore_generation
                    .is_none_or(|id| b.restore_generation == id.to_string())
        })
    }
}

/// Вызывающий держит курсор CJ. Сначала ждём очередь, затем читаем
/// резерв и исходную выдачу заново, в том числе после удаления разговора.
pub(crate) async fn receive(
    conn: &mut PgConnection,
    machine: Uuid,
    command: Uuid,
    attempt: i32,
    position: Option<Position<'_>>,
    receipt: Receipt,
    correlation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let Some(Position {
        journal,
        seq,
        intents,
    }) = position
    else {
        return Ok(false);
    };
    let locked: Option<Uuid> = sqlx::query_scalar(
        "select q.conversation_id from queue_state q
           join go_native_reservations r on r.conversation_id=q.conversation_id
          where r.command_id=$1 and r.machine_id=$2 for update of q",
    )
    .bind(command)
    .bind(machine)
    .fetch_optional(&mut *conn)
    .await?;
    if locked.is_none() {
        return Ok(false);
    }
    let row: Option<Reserved> = sqlx::query_as(
        "select r.conversation_id,r.execution_id,r.execution_generation,c.kind,
                c.payload->>'native_command' as envelope,r.binding,r.input_id,
                i.issuance_id,i.source_profile_id,i.restore_generation
           from go_native_reservations r join commands c on c.id=r.command_id
           join machines m on m.id=r.machine_id and m.owner_id=r.owner_id
           left join go_native_transfer_intents i on i.command_id=r.command_id
          where r.command_id=$1 and r.machine_id=$2 and m.cj_journal_id=$3
            and c.dispatch_attempt=$4 and c.delivery_state='native_reserved'
            and (i.command_id is null or i.dispatch_attempt=$4)
            and r.start_anchor=(c.kind='go_native_start') and r.target_command_id is null
            and r.authority_actor is not null and c.payload->>'native_command' is not null",
    )
    .bind(command)
    .bind(machine)
    .bind(journal)
    .bind(attempt)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row.filter(|r| r.matches(command, machine, attempt)) else {
        return Ok(false);
    };
    // После Stored возможен отказ до передачи. Ни одно из наблюдений
    // не удостоверяет отсутствие исполнения и не снимает расход.
    let fact = match receipt {
        _ if !row.issuance_id.is_some_and(|id| intents.contains(&id)) => "unissued",
        Receipt::Stored => "stored",
        Receipt::Rejected => "rejected",
    };
    let inserted = sqlx::query(
        "insert into go_native_journal_facts(command_id,fact,journal_id,seq)
         values($1,$2,$3,$4) on conflict (command_id,fact) do nothing",
    )
    .bind(command)
    .bind(fact)
    .bind(journal)
    .bind(seq)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if inserted == 1 && row.kind == "go_native_start" {
        notice_start(conn, row.conversation_id).await?;
    }
    if inserted == 1 && row.kind == "go_native_input" && fact != "unissued" {
        super::lifecycle::apply_cj_input_receipt_in_tx(
            conn,
            machine,
            command,
            attempt,
            journal,
            matches!(receipt, Receipt::Stored),
            correlation_id,
        )
        .await?;
    }
    Ok(true)
}

/// Хаб принимает SJ под замком очереди целевого исполнения. Сопровождение
/// открывает журнал и пишет starting до запуска CLI. Отдельно запоминаем
/// переход к running, чтобы ни сверка, ни прежний курсор его не заменили.
pub(crate) async fn observe_start(
    conn: &mut PgConnection,
    machine: Uuid,
    execution: Uuid,
    position: Position<'_>,
    body: &Body,
) -> Result<(), sqlx::Error> {
    let Position {
        journal,
        seq,
        intents,
    } = position;
    let (generation, fact, previous, state) = match body {
        Body::JournalOpened(f)
            if seq == 1
                && f.supervisor_protocol_version
                    == canterlot_proto::limits::IPC_PROTOCOL_VERSION =>
        {
            (f.generation, "opened", None, "created")
        }
        Body::ExecutionState(f)
            if f.outcome.is_empty() && !f.fresh_fork && f.execution_id == execution.to_string() =>
        {
            match f.state.as_str() {
                "starting" if seq == 2 => (f.generation, "starting", Some("opened"), "created"),
                "running" if seq > 2 => (f.generation, "running", Some("starting"), "starting"),
                _ => return Ok(()),
            }
        }
        _ => return Ok(()),
    };
    let Ok(generation) = i64::try_from(generation) else {
        return Ok(());
    };
    // Уникальный якорь и исключение обычного запуска действуют для всего
    // исполнения. Существующий или второй SJ не может стать его подтверждением.
    let conversation: Option<Uuid> = sqlx::query_scalar(
        "insert into go_native_journal_facts(command_id,fact,journal_id,seq)
         select r.command_id,$1,j.journal_id,$2
           from go_native_reservations r
           join commands c on c.id=r.command_id and c.kind='go_native_start'
           join go_native_transfer_intents i on i.command_id=r.command_id
                and i.dispatch_attempt=c.dispatch_attempt
           join executions e on e.id=r.execution_id
           join journal_cursors j on j.execution_id=e.id and j.machine_id=r.machine_id
          where r.start_anchor and r.execution_id=$3 and r.execution_generation=$4
            and r.machine_id=$5 and r.authority_actor is not null and e.state=$6
            and ($1<>'running' or e.generation=1 or e.native_conversation_id=nullif($10,''))
            and j.journal_id=$7 and j.kind='sj' and not j.closed and not j.discarded
            and not exists(select 1 from journal_cursors other
                            where other.execution_id=e.id and other.journal_id<>j.journal_id)
            and (($8::text is null and i.issuance_id=any($9)) or exists(select 1 from go_native_journal_facts f
                where f.command_id=r.command_id and f.journal_id=j.journal_id and f.fact=$8))
         on conflict (command_id,fact) do nothing
         returning (select conversation_id from commands where id=go_native_journal_facts.command_id)",
    )
    .bind(fact)
    .bind(seq)
    .bind(execution)
    .bind(generation)
    .bind(machine)
    .bind(state)
    .bind(journal)
    .bind(previous)
    .bind(intents)
    .bind(match body {
        Body::ExecutionState(f) => f.native_conversation_id.as_str(),
        _ => "",
    })
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(conversation) = conversation.filter(|_| fact == "running") {
        notice_start(conn, conversation).await?;
    }
    Ok(())
}

pub(super) const START_NOTICE: &str = "go_native_start_fact";

async fn notice_start(conn: &mut PgConnection, conversation: Uuid) -> Result<(), sqlx::Error> {
    let scope = crate::events::Scope::Conversation { id: conversation }.key();
    sqlx::query("select pg_notify($1,$2)")
        .bind(crate::events::CHANNEL)
        .bind(crate::bus::notice_payload(&scope, START_NOTICE))
        .execute(conn)
        .await?;
    Ok(())
}

/// Проверить установленный запуск в транзакции будущего допуска. Не даёт
/// права на отправку или повтор. Вызывающий отдельно проверяет сам ввод,
/// доступ к цели и очередь. До вызова нельзя держать замки очереди.
pub async fn established_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    registry: &crate::session::Registry,
    control: super::ExecutionControl,
    key: super::reservation::OperationKey<'_>,
    limits: &crate::config::LimitsConfig,
) -> Result<bool, super::ApprovalError> {
    use super::reservation::issuance::check_reserved_eligibility_in_tx;
    let Some(Kind::GoNativeStart(start)) = &key.command.kind else {
        return Ok(false);
    };
    let Some(binding) = start
        .binding
        .as_ref()
        .filter(|_| valid_command(key.command))
    else {
        return Ok(false);
    };
    let Some(launch) = start.start.as_ref() else {
        return Ok(false);
    };
    let (Ok(command), Ok(execution)) = (
        key.command.command_id.parse::<Uuid>(),
        key.command.execution_id.parse::<Uuid>(),
    ) else {
        return Ok(false);
    };
    let scope = control.scope();
    if super::prove_execution_in_tx(tx, registry, control, binding, limits)
        .await?
        .is_none()
    {
        return Ok(false);
    }
    sqlx::query("select owner_id from go_usage_poll_state where owner_id=$1 and provider='opencode' and account=$2 for update")
        .bind(scope.owner).bind(&binding.usage_source).execute(&mut **tx).await?;
    let queue: Option<bool> = sqlx::query_scalar(
        "select not closed from queue_state where conversation_id=$1 for update",
    )
    .bind(key.conversation)
    .fetch_optional(&mut **tx)
    .await?;
    if queue != Some(true) {
        return Ok(false);
    }
    let chat: Option<Uuid> = sqlx::query_scalar(
        "select id from conversations where id=$1 and owner_id=$2 and machine_id=$3
          and harness=$4 and model=$5 and trashed_at is null for no key update",
    )
    .bind(key.conversation)
    .bind(scope.owner)
    .bind(scope.machine)
    .bind(&binding.harness)
    .bind(&binding.model)
    .fetch_optional(&mut **tx)
    .await?;
    if chat.is_none() {
        return Ok(false);
    }
    let current: Option<Uuid> = sqlx::query_scalar(
        "select id from executions where id=$1 and conversation_id=$2 and state='running'
          and outcome is null and not hibernate_requested and not fresh_fork for no key update",
    )
    .bind(execution)
    .bind(key.conversation)
    .fetch_optional(&mut **tx)
    .await?;
    if current.is_none() {
        return Ok(false);
    }
    // Запрошенная история не доказывает, что CLI открыл именно её.
    // Сверяем ответ SJ и закреплённые настройки при каждом допуске ввода.
    if key.command.execution_generation > 1
        && (launch.native_conversation_id.is_empty()
            || !super::lifecycle::fixed_start_settings_in_tx(tx,key.conversation,launch).await?
            || !sqlx::query_scalar::<_,bool>(
                "select exists(select 1 from executions where id=$1 and native_conversation_id=$2 and not owner_stop_requested)")
                .bind(execution).bind(&launch.native_conversation_id).fetch_one(&mut **tx).await?)
    { return Ok(false); }
    sqlx::query("select go_native_lock_execution_mode($1)")
        .bind(execution)
        .execute(&mut **tx)
        .await?;
    if crate::rewinds::model_work_blocked(tx, execution).await? {
        return Ok(false);
    }
    // Курсоры не блокируем под очередью. Приём держит её до фиксации,
    // поэтому обе последовательности должны быть уже видны целиком.
    // Чистый CJ на уровне курсора или выше на момент отчёта — не потеря:
    // сравниваем сохранённую пару отчёта, а не сегодняшний курсор. Отчёт SJ
    // и любой неснятый стоп остаются консервативными.
    let confirmed: bool = sqlx::query_scalar(
        "select exists (
            select 1 from go_native_reservations r
            join commands c on c.id=r.command_id and c.kind='go_native_start'
            join machines m on m.id=r.machine_id and m.owner_id=r.owner_id
            join go_native_transfer_intents i on i.command_id=r.command_id
                and i.dispatch_attempt=c.dispatch_attempt
            join go_native_journal_facts s on s.command_id=r.command_id and s.fact='stored'
            join go_native_journal_facts a on a.command_id=r.command_id and a.fact='running'
            join go_native_journal_facts o on o.command_id=r.command_id and o.fact='opened'
                and o.journal_id=a.journal_id
            join go_native_journal_facts t on t.command_id=r.command_id and t.fact='starting'
                and t.journal_id=a.journal_id
            join journal_cursors cj on cj.machine_id=m.id and cj.journal_id=m.cj_journal_id
                and cj.kind='cj' and cj.journal_id=s.journal_id and cj.committed_seq>=s.seq
            join journal_cursors sj on sj.machine_id=m.id and sj.execution_id=r.execution_id
                and sj.kind='sj' and sj.journal_id=a.journal_id and sj.committed_seq>=a.seq
           where r.command_id=$1 and r.execution_id=$2 and r.start_anchor and r.authority_actor in ('owner','delegate')
             and i.source_profile_id::text=$3 and i.restore_generation=$4
             and not cj.closed and not cj.discarded and not sj.closed and not sj.discarded
             and not exists(select 1 from go_native_journal_facts f
                 where f.command_id=r.command_id and f.fact in ('rejected','unissued','disputed'))
             and not exists(select 1 from journal_cursors other
                 where other.execution_id=r.execution_id and other.journal_id<>sj.journal_id)
             and not exists(select 1 from journal_losses l
                 where l.journal_id=cj.journal_id
                   and (l.machine_id<>cj.machine_id
                        or l.last_intact_seq<l.committed_seq))
             and not exists(select 1 from journal_losses l
                 where l.journal_id=sj.journal_id)
             and not exists(select 1 from journal_stops where journal_id in (cj.journal_id,sj.journal_id))
             and not exists(select 1 from executions where conversation_id=r.conversation_id
                 and generation>r.execution_generation)
             and not exists(select 1 from commands where execution_id=r.execution_id
                 and kind='stop_execution' and delivery_state<>'completed')
             and not exists(select 1 from go_native_reservations p
                 where p.execution_id=r.execution_id and p.binding<>r.binding)
             and not go_native_execution_conflicts(r.execution_id)
             and not exists(select 1 from go_chat_bindings where conversation_id=r.conversation_id)
        )",
    )
    .bind(command)
    .bind(execution)
    .bind(&binding.source_profile_id)
    .bind(scope.restore)
    .fetch_one(&mut **tx)
    .await?;
    // После ожидания снова проверяем точное тело, поколение, решение,
    // источник расхода и воплощение текущего управляющего соединения.
    Ok(confirmed
        && start_undisputed(tx, command).await?
        && check_reserved_eligibility_in_tx(tx, registry, control, key, limits)
            .await?
            .is_some())
}

fn publication_key(journal: Uuid) -> String {
    format!("canterlot:journal-stop:{journal}")
}

pub(crate) async fn lock_stop_publication(
    conn: &mut PgConnection,
    journal: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(publication_key(journal))
        .execute(conn)
        .await?;
    Ok(())
}

/// После established_in_tx очередь защищает факты запуска, а замок машины
/// исключает публикацию потери из Hello. Обычный стоп пишется отдельно.
/// Его INSERT берёт совместимый KEY SHARE машины, а UPDATE может вообще
/// не проверять внешний ключ. Вместо усиления замка всей машины защищаем
/// только исходные журналы. Под очередью и счётчиками никогда не ждём
/// писателя или курсор. Занятый ключ означает отказ от выдачи.
pub(super) async fn protect_launch_journals(
    conn: &mut PgConnection,
    start: Uuid,
) -> Result<bool, sqlx::Error> {
    let journals: Vec<Uuid> = sqlx::query_scalar(
        "select journal_id from go_native_journal_facts
          where command_id=$1 and fact in ('stored','running') order by journal_id",
    )
    .bind(start)
    .fetch_all(&mut *conn)
    .await?;
    if journals.len() != 2 || journals[0] == journals[1] {
        return Ok(false);
    }
    for &journal in &journals {
        let held: bool =
            sqlx::query_scalar("select pg_try_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(publication_key(journal))
                .fetch_one(&mut *conn)
                .await?;
        if !held {
            return Ok(false);
        }
    }
    // Отдельный оператор READ COMMITTED после обоих замков видит и стоп,
    // успевший зафиксироваться между первоначальным чтением и захватом.
    sqlx::query_scalar("select not exists(select 1 from journal_stops where journal_id=any($1))")
        .bind(&journals)
        .fetch_one(conn)
        .await
}

fn start_dispute_key(start: Uuid) -> String {
    format!("canterlot:native-start-dispute:{start}")
}

async fn start_undisputed(conn: &mut PgConnection, start: Uuid) -> Result<bool, sqlx::Error> {
    // Проверка обновления создаёт старую выдачу на схеме до 0236. На этой
    // схеме приём ещё не ведёт проверенную историю.
    #[cfg(any(test, feature = "testkit"))]
    if !sqlx::query_scalar::<_, bool>(
        "select to_regclass('go_native_screened_records') is not null",
    )
    .fetch_one(&mut *conn)
    .await?
    {
        return Ok(true);
    }
    sqlx::query_scalar(
        "select not exists(select 1 from go_native_screened_records
                            where command_id=$1 and dispute)",
    )
    .bind(start)
    .fetch_one(conn)
    .await
}

/// Вызывается после всех ожидающих блокировок. Под очередью не ждём приём:
/// публикация спора могла уже захватить курсор или другую строку очереди.
/// Ключ относится к команде Start, поэтому соседний запуск на общем CJ
/// сохраняет право на выдачу.
pub(super) async fn protect_start_disputes(
    conn: &mut PgConnection,
    start: Uuid,
) -> Result<bool, sqlx::Error> {
    let held: bool =
        sqlx::query_scalar("select pg_try_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(start_dispute_key(start))
            .fetch_one(&mut *conn)
            .await?;
    if !held {
        return Ok(false);
    }
    // Новый снимок READ COMMITTED после захвата видит спор, который мог
    // зафиксироваться после первой проверки established_in_tx.
    start_undisputed(conn, start).await
}

pub(crate) mod applied_history;
