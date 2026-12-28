use canterlot_proto::worker::v1::{JournalClosed, JournalRecord, RecordBody, record_body::Body};
use prost::Message;
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

#[cfg(any(test, feature = "testkit"))]
mod proof;
#[cfg(any(test, feature = "testkit"))]
pub use proof::{AppliedHistory, AppliedHistoryRequest, applied_history_in_tx};

#[derive(Clone, Copy)]
pub(crate) struct Journal {
    pub machine: Uuid,
    pub id: Uuid,
    pub active: bool,
}

fn body(record: &JournalRecord) -> Option<&Body> {
    record.body.as_ref()?.body.as_ref()
}

enum Target<'a> {
    Command(&'a str),
    Execution(&'a str),
}

/// Здесь учитываются только квитанции, управление и границы выполнения.
/// Поток блоков, диагностика и обычные наблюдения лимитов не архивируются.
fn subject(body: &Body) -> Option<(Target<'_>, &'static str)> {
    use Target::{Command, Execution};
    Some(match body {
        Body::CommandStored(f) => (Command(&f.command_id), "stored"),
        Body::CommandRejected(f) => (Command(&f.command_id), "rejected"),
        Body::DispatchDeferred(f) => (Command(&f.command_id), "deferred"),
        Body::TransmissionStarted(f) => (Command(&f.command_id), "transmission"),
        Body::InputAccepted(f) => (Command(&f.command_id), "accepted"),
        Body::AcceptanceUnconfirmed(f) => (Command(&f.command_id), "unconfirmed"),
        Body::InputRejected(f) => (Command(&f.command_id), "input_rejected"),
        Body::CancelWon(f) => (Command(&f.command_id), "cancel"),
        Body::CancelLost(f) => (Command(&f.command_id), "cancel"),
        Body::InputWithdrawn(f) => (Command(&f.command_id), "withdraw"),
        Body::WithdrawRefused(f) => (Command(&f.command_id), "withdraw"),
        Body::RunFinished(f) => (Command(&f.input_command_id), "finished"),
        Body::LimitReached(f) => (Command(&f.input_command_id), "named_limit"),
        Body::InterruptStatus(f) => (Command(&f.command_id), "status"),
        Body::CompactionStatus(f) => (Command(&f.command_id), "status"),
        Body::JournalOpened(f) => (Execution(&f.execution_id), "opened"),
        Body::ExecutionState(f) => (Execution(&f.execution_id), "state"),
        Body::JournalClosed(f) => (Execution(&f.execution_id), "closed"),
        _ => return None,
    })
}

fn canonical_uuid(value: &str) -> bool {
    value
        .parse::<Uuid>()
        .is_ok_and(|id| id.to_string() == value)
}

/// Формат last_record_digest в приёме SJ. Для закрытия нужен только конец
/// журнала, поэтому отдельная копия отпечатка в истории не требуется.
pub(crate) fn user_stop_digest(execution: Uuid, generation: u64) -> Vec<u8> {
    let body = RecordBody {
        body: Some(Body::JournalClosed(JournalClosed {
            execution_id: execution.to_string(),
            generation,
            reason: "user_stop".into(),
        })),
    };
    Sha256::digest(body.encode_to_vec()).to_vec()
}

/// Прежний формат тега сохраняется для записей без метаданных запуска.
fn equality_tag(body: &Body) -> Option<Vec<u8>> {
    let safe = match body {
        Body::CommandStored(f) => canonical_uuid(&f.command_id),
        Body::JournalOpened(f) => canonical_uuid(&f.execution_id),
        Body::ExecutionState(f) => {
            canonical_uuid(&f.execution_id)
                && matches!(f.state.as_str(), "starting" | "running")
                && f.outcome.is_empty()
                && f.native_conversation_id.is_empty()
                && f.canonical_workdir.is_empty()
                && f.canonical_source.is_empty()
                && f.interrupted_git.is_none()
        }
        _ => false,
    };
    safe.then(|| {
        Sha256::digest(
            RecordBody {
                body: Some(body.clone()),
            }
            .encode_to_vec(),
        )
        .to_vec()
    })
}

/// Тег метаданных действителен только для применённого running исходного SJ.
/// Позиция и якорь входят в тег, чтобы одинаковые метаданные разных запусков
/// не давали одинаковый отпечаток. Поля кодируются целиком, до нормализации.
fn running_tag(journal: Journal, record: &JournalRecord, command: Uuid) -> Option<Vec<u8>> {
    let Body::ExecutionState(state) = body(record)? else {
        return None;
    };
    if state.state != "running"
        || !canonical_uuid(&state.execution_id)
        || !state.outcome.is_empty()
        || state.interrupted_git.is_some()
    {
        return None;
    }
    let mut tag = Sha256::new();
    tag.update(b"canterlot/go-native/start-running/v1\0");
    tag.update(journal.machine.as_bytes());
    tag.update(journal.id.as_bytes());
    tag.update(command.as_bytes());
    tag.update(record.encode_to_vec());
    Some(tag.finalize().to_vec())
}

/// Связь со старой завершённой командой управления так же существенна, как
/// связь с ожидающей. Неверная попытка квитанции не меняет адресата управления.
async fn attribution(
    conn: &mut PgConnection,
    machine: Uuid,
    subject: Option<(Target<'_>, &'static str)>,
    fallback_execution: Option<Uuid>,
) -> Result<Vec<(Uuid, &'static str)>, sqlx::Error> {
    let (command, execution, class) = match subject {
        Some((Target::Command(id), class)) => (id.parse::<Uuid>().ok(), None, class),
        Some((Target::Execution(id), class)) => (None, id.parse::<Uuid>().ok(), class),
        None => (None, None, "unknown"),
    };
    if let Some(command) = command {
        let target: Option<(Uuid, bool)> = sqlx::query_as(
            "select r.command_id, r.command_id<>c.id
               from commands c
               join go_native_reservations r on r.machine_id=c.machine_id
                  and r.conversation_id=c.conversation_id and r.execution_id=c.execution_id
                  and r.execution_generation=c.execution_generation
                  and (r.command_id=c.id
                    or (c.kind in ('cancel_input','withdraw_input','interrupt')
                        and r.command_id=c.target_command_id)
                    or (c.kind='stop_execution' and r.start_anchor))
               join commands target on target.id=r.command_id
              where c.id=$1 and c.machine_id=$2
                and (r.command_id=c.id or c.kind='stop_execution'
                     or (target.kind='go_native_input'
                         and c.payload->>'target_dispatch_attempt'=target.dispatch_attempt::text))",
        )
        .bind(command)
        .bind(machine)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some((id, control)) = target {
            return Ok(vec![(id, if control { "control_receipt" } else { class })]);
        }
    }
    if execution.is_none() && fallback_execution.is_none() {
        return Ok(Vec::new());
    }
    let anchors: Vec<Uuid> = sqlx::query_scalar(
        "select command_id from go_native_reservations
          where machine_id=$1 and start_anchor and execution_id in ($2,$3)
          order by command_id",
    )
    .bind(machine)
    .bind(execution)
    .bind(fallback_execution)
    .fetch_all(conn)
    .await?;
    Ok(anchors.into_iter().map(|id| (id, class)).collect())
}

async fn insert(
    conn: &mut PgConnection,
    journal: Journal,
    seq: i64,
    command: Uuid,
    class: &str,
    outcome: &str,
    tag: Option<&[u8]>,
) -> Result<(), sqlx::Error> {
    // Ключ родителя берётся без ожидания. Удаление могло выиграть после
    // чтения адресата или держать строку за очередью другого разговора.
    sqlx::query(
        "insert into go_native_screened_records(command_id,journal_id,seq,class,outcome,equality_tag)
         select r.command_id,$3,$4,$5,$6,$7
           from go_native_reservations r where r.command_id=$1 and r.machine_id=$2
           for key share of r nowait
         on conflict do nothing",
    )
    .bind(command)
    .bind(journal.machine)
    .bind(journal.id)
    .bind(seq)
    .bind(class)
    .bind(outcome)
    .bind(tag)
    .execute(conn)
    .await?;
    Ok(())
}

async fn insert_dispute(
    conn: &mut PgConnection,
    journal: Journal,
    seq: i64,
    command: Uuid,
    class: &str,
) -> Result<(), sqlx::Error> {
    // Старый повтор может не держать очередь. Совместимый замок писателя
    // отделяет его фиксацию от решения о выдаче, не связывая писателей между
    // собой даже при споре о нескольких запусках в одной пачке.
    sqlx::query(
        "select pg_advisory_xact_lock_shared(hashtextextended($3, 0))
           from go_native_reservations
          where command_id=$1 and machine_id=$2 and start_anchor",
    )
    .bind(command)
    .bind(journal.machine)
    .bind(super::start_dispute_key(command))
    .execute(&mut *conn)
    .await?;
    insert(conn, journal, seq, command, class, "disputed", None).await
}

/// После успешного применения или после отката отказа, в той же транзакции,
/// что и движение курсора. Положительные строки определяются позицией факта,
/// а не общим bool обработчика, где успех может означать отсутствие изменений.
pub(crate) async fn screen(
    conn: &mut PgConnection,
    journal: Journal,
    record: &JournalRecord,
    ignored: Option<bool>,
    execution: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    if !journal.active {
        return Ok(());
    }
    let subject = body(record).and_then(subject);
    let fallback = if ignored.is_none() || matches!(&subject, Some((Target::Execution(_), _))) {
        execution
    } else {
        None
    };
    let targets = attribution(conn, journal.machine, subject, fallback).await?;
    if targets.is_empty() {
        return Ok(());
    }
    let tag = body(record).and_then(equality_tag);
    let seq = record.seq as i64;
    for (command, class) in targets {
        let applied = if ignored != Some(false) {
            false
        } else if let Some(Body::JournalClosed(fact)) = body(record) {
            // Приём уже проверил исполнение и поколение. Только применённый
            // user_stop на последней позиции получает неизменяемое свидетельство.
            // Старые строки noop и повторы его не создают.
            if let Some(id) = execution
                && fact.reason == "user_stop"
            {
                sqlx::query_scalar(
                    "select exists(select 1 from journal_cursors
                      where journal_id=$1 and execution_id=$2 and committed_seq=$3
                        and kind='sj' and closed and not discarded and last_record_digest=$4)",
                )
                .bind(journal.id)
                .bind(id)
                .bind(seq)
                .bind(user_stop_digest(id, fact.generation))
                .fetch_one(&mut *conn)
                .await?
            } else {
                false
            }
        } else {
            sqlx::query_scalar(
                "select exists (
                    select 1 from go_native_journal_facts
                     where command_id=$1 and journal_id=$2 and seq=$3 and fact not in ('disputed','unissued')
                    union all
                    select 1 from go_native_input_facts
                     where command_id=$1 and journal_id=$2 and seq=$3
                 )",
            )
            .bind(command)
            .bind(journal.id)
            .bind(seq)
            .fetch_one(&mut *conn)
            .await?
        };
        let outcome = match (ignored, applied) {
            (None, _) => "contained",
            (Some(true), _) => "ignored",
            (Some(false), true) => "applied",
            (Some(false), false) => "noop",
        };
        let position_tag = if tag.is_none() && applied && class == "state" {
            running_tag(journal, record, command)
        } else {
            None
        };
        let tag = tag
            .as_deref()
            .filter(|_| class != "control_receipt")
            .or(position_tag.as_deref());
        insert(conn, journal, seq, command, class, outcome, tag).await?;
    }
    Ok(())
}

/// Повтор сравнивается с исходной позицией. Адрес из тела повтора может
/// добавить только спор для собственного резерва той же машины.
pub(crate) async fn screen_replay(
    conn: &mut PgConnection,
    journal: Journal,
    record: &JournalRecord,
    known_mismatch: bool,
) -> Result<(), sqlx::Error> {
    if !journal.active {
        return Ok(());
    }
    let seq = record.seq as i64;
    let original: Vec<(Uuid, String, Option<Vec<u8>>, bool)> = sqlx::query_as(
        "select s.command_id,s.class,s.equality_tag,
                r.start_anchor and s.class='state' and s.outcome='applied'
           from go_native_screened_records s join go_native_reservations r using(command_id)
          where r.machine_id=$1 and s.journal_id=$2 and s.seq=$3 and not s.dispute",
    )
    .bind(journal.machine)
    .bind(journal.id)
    .bind(seq)
    .fetch_all(&mut *conn)
    .await?;
    if !known_mismatch {
        let exact = if let Some(tag) = body(record).and_then(equality_tag) {
            original
                .iter()
                .any(|(_, _, old, _)| old.as_ref() == Some(&tag))
        } else if let [(command, _, Some(old), true)] = original.as_slice() {
            running_tag(journal, record, *command).as_ref() == Some(old)
        } else {
            false
        };
        if exact {
            return Ok(());
        }
    }
    let claimed = attribution(conn, journal.machine, body(record).and_then(subject), None).await?;
    for (command, class, _, _) in original {
        insert_dispute(conn, journal, seq, command, &class).await?;
    }
    for (command, class) in claimed {
        insert_dispute(conn, journal, seq, command, class).await?;
    }
    Ok(())
}

/// Повтор ниже головы не ждёт замок курсора. Для пачки сначала выбираем
/// позиции исходных свидетельств, включая повторы с нетематическим телом.
pub(crate) async fn replay_candidates<'a>(
    pool: &sqlx::PgPool,
    journal: Journal,
    records: &[&'a JournalRecord],
) -> Result<Vec<&'a JournalRecord>, sqlx::Error> {
    let seqs: Vec<_> = records.iter().map(|record| record.seq as i64).collect();
    let originals: std::collections::BTreeSet<i64> = sqlx::query_scalar(
        "select s.seq from go_native_screened_records s
           join go_native_reservations r using(command_id)
          where r.machine_id=$1 and s.journal_id=$2 and s.seq=any($3) and not s.dispute",
    )
    .bind(journal.machine)
    .bind(journal.id)
    .bind(&seqs)
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    Ok(records
        .iter()
        .copied()
        .filter(|record| {
            originals.contains(&(record.seq as i64)) || body(record).and_then(subject).is_some()
        })
        .collect())
}

/// Вызывающий держит курсор и прошёл все новые номера без пропусков. Старый
/// писатель может увеличить committed_seq, но уже не восстановит покрытие.
pub(crate) async fn advance(
    conn: &mut PgConnection,
    journal: Journal,
    seq: i64,
    digest: Option<&[u8]>,
) -> Result<(), sqlx::Error> {
    #[cfg(any(test, feature = "testkit"))]
    if !journal.active {
        sqlx::query(
            "update journal_cursors set committed_seq=$3, last_record_digest=$4, updated_at=clock_timestamp()
              where machine_id=$1 and journal_id=$2",
        )
        .bind(journal.machine)
        .bind(journal.id)
        .bind(seq)
        .bind(digest)
        .execute(conn)
        .await?;
        return Ok(());
    }
    sqlx::query(
        "update journal_cursors
            set native_screen_floor=coalesce(native_screen_floor,committed_seq+1),
                native_screen_head=case when native_screen_head is null or native_screen_head=committed_seq
                                        then $3 else native_screen_head end,
                committed_seq=$3, last_record_digest=$4, updated_at=clock_timestamp()
          where machine_id=$1 and journal_id=$2",
    )
    .bind(journal.machine)
    .bind(journal.id)
    .bind(seq)
    .bind(digest)
    .execute(conn)
    .await?;
    Ok(())
}
