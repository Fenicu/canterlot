use super::*;
use crate::quota_lifecycle;
use crate::session::NativeCommandScope;

pub struct ReservedEligibility {
    pub scope: NativeCommandScope,
    pub(in crate::go_native_approval) price: ReservedPrice,
}

pub(in crate::go_native_approval) enum ReservedPrice {
    Free,
    Paid(PaidValidity),
}

// Для уже проверенного замера под замком пары меняется только время.
// Не добавляем ход к нагрузке и не выбираем другой источник при ожидании.
pub(in crate::go_native_approval) struct PaidValidity {
    checked_at: chrono::DateTime<chrono::Utc>,
    started_at: chrono::DateTime<chrono::Utc>,
    max_age: std::time::Duration,
    reset: chrono::DateTime<chrono::Utc>,
}

impl PaidValidity {
    pub(in crate::go_native_approval) fn new(
        checked_at: chrono::DateTime<chrono::Utc>,
        snapshot: &crate::go_usage::PublishedSnapshot,
        limits: &LimitsConfig,
    ) -> Self {
        Self {
            checked_at,
            started_at: snapshot.hub_started_at,
            max_age: quota_lifecycle::snapshot_max_age(limits),
            reset: snapshot
                .rolling
                .resets_at
                .min(snapshot.weekly.resets_at)
                .min(snapshot.monthly.resets_at),
        }
    }

    pub(in crate::go_native_approval) async fn deadline(
        &self,
        conn: &mut sqlx::PgConnection,
    ) -> Result<Option<tokio::time::Instant>, sqlx::Error> {
        // Отсчёт до запроса консервативно включает и сам запрос. После него
        // замки реестра и канала не могут продлить разрешение. Назад часы
        // БД тоже не должны сдвинуть уже проверенную границу.
        let anchor = tokio::time::Instant::now();
        let now: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("select clock_timestamp()")
            .fetch_one(conn)
            .await?;
        if now < self.checked_at || now >= self.reset {
            return Ok(None);
        }
        let Some(age_left) = (now - self.started_at)
            .to_std()
            .ok()
            .and_then(|age| self.max_age.checked_sub(age))
        else {
            return Ok(None);
        };
        // Возраст допустим включительно, сброс окна — строго до границы.
        let remaining = (self.reset - now)
            .to_std()
            .unwrap_or_default()
            .min(age_left + std::time::Duration::from_nanos(1));
        let deadline = anchor + remaining;
        Ok((deadline > tokio::time::Instant::now()).then_some(deadline))
    }
}

/// Текущие полномочия и расход для точного резерва в транзакции READ COMMITTED.
/// Вызывать с доверенной областью Control, захваченной до ожидания замков.
/// Порядок: владелец, машина, строка владельца, поколение, пара, затем
/// очередь и исполнение (если нужны вызывающему), команды и назначения.
/// Для проверки очереди и исполнения вызывающий сначала берёт префикс
/// через живое доказательство, затем эти замки, затем вызывает эту проверку.
/// Время проверки расхода берётся после ожидания замков. Вызывающий
/// удерживает замки до решения и повторяет проверку после нового ожидания.
/// Эффективная привязка, очередь, доступ к цели, жизненный цикл, история
/// выдачи и сама отправка проверяются отдельно.
pub async fn check_reserved_eligibility_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    control: ExecutionControl,
    key: OperationKey<'_>,
    limits: &LimitsConfig,
) -> Result<Option<ReservedEligibility>, ApprovalError> {
    check_in_tx(tx, registry, control, key, limits, Purpose::Delivery).await
}

/// Только после подтверждения Start обоими журналами. Эта проверка
/// не выдаёт разрешения на повторную отправку исходной команды.
pub(in crate::go_native_approval) async fn check_established_start_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    control: ExecutionControl,
    key: OperationKey<'_>,
    limits: &LimitsConfig,
) -> Result<bool, ApprovalError> {
    let eligibility = check_in_tx(
        tx,
        registry,
        control,
        key,
        limits,
        Purpose::EstablishedStart,
    )
    .await?;
    Ok(eligibility.is_some())
}

enum Purpose {
    Delivery,
    EstablishedStart,
}

async fn check_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    control: ExecutionControl,
    key: OperationKey<'_>,
    limits: &LimitsConfig,
    purpose: Purpose,
) -> Result<Option<ReservedEligibility>, ApprovalError> {
    let command = key.command;
    let Some(op) = Operation::parse(command).filter(|_| valid_command(command)) else {
        return Ok(None);
    };
    if op.running.is_some() && op.binding.pricing != GoPricing::Free as i32 {
        return Ok(None);
    }
    let (Ok(command_id), Ok(execution), Ok(generation)) = (
        command.command_id.parse::<Uuid>(),
        command.execution_id.parse::<Uuid>(),
        i64::try_from(command.execution_generation),
    ) else {
        return Ok(None);
    };
    let Some(mut proof) = prove_execution_in_tx(tx, registry, control, op.binding, limits).await?
    else {
        return Ok(None);
    };
    if proof.control != control {
        return Ok(None);
    }
    let scope = control.scope();
    // Строки резерва и его цели неизменяемы, но удаление должно ждать
    // решения вызывающего. Обе команды берутся в порядке UUID.
    let locked: Vec<Uuid> = sqlx::query_scalar(
        "select c.id from commands c join go_native_reservations r on r.command_id=c.id
          where r.owner_id=$2 and (c.id=$1 or c.id=(
                select target_command_id from go_native_reservations where command_id=$1))
          order by c.id for key share of c,r",
    )
    .bind(command_id)
    .bind(scope.owner)
    .fetch_all(&mut **tx)
    .await?;
    if locked.len() != 1 + usize::from(op.running.is_some()) {
        return Ok(None);
    }
    let Some((expected_minutes, selection)) =
        revalidate_proved_authority_in_tx(tx, key, &op, command_id, &proof).await?
    else {
        return Ok(None);
    };

    let exact: bool = sqlx::query_scalar(
        "select exists(
            select 1 from go_native_reservations r join commands c on c.id=r.command_id
            where r.command_id=$1 and c.dispatch_attempt=$2 and r.execution_id=$3
              and r.execution_generation=$4 and r.harness=$5
              and r.input_id is not distinct from $6 and r.running_command_id is not distinct from $7
              and (r.target_command_id is null or exists (
                  select 1 from go_native_reservations t join commands tc on tc.id=t.command_id
                   where t.command_id=r.target_command_id and tc.kind='go_native_input'
                     and t.owner_id=r.owner_id and t.conversation_id=r.conversation_id
                     and t.execution_id=r.execution_id and t.execution_generation=r.execution_generation
                     and t.binding=r.binding and t.input_id=r.input_id
                     and t.activation_epoch=r.activation_epoch and t.confirmation_id=r.confirmation_id))
        )",
    )
    .bind(command_id)
    .bind(command.dispatch_attempt as i32)
    .bind(execution)
    .bind(generation)
    .bind(&op.binding.harness)
    .bind(op.input)
    .bind(op.running)
    .fetch_one(&mut **tx)
    .await?;
    if !exact {
        return Ok(None);
    }

    if op.charges_turn() {
        let billing = match &proof.measurement {
            ExecutionMeasurement::Free => TurnBilling::Free,
            ExecutionMeasurement::Paid(_) => TurnBilling::Paid,
        };
        let assigned: Option<Uuid> = sqlx::query_scalar(
            "select turn_id from quota_turn_assignments
              where turn_id=$1 and owner_id=$2 and conversation_id=$3 and harness=$4
                and subscription='opencode' and account=$5 and billing=$6 and state='assigned'
                and transmission_started_at is null
              for update",
        )
        .bind(command_id)
        .bind(scope.owner)
        .bind(key.conversation)
        .bind(&op.binding.harness)
        .bind(&op.binding.usage_source)
        .bind(billing.as_str())
        .fetch_optional(&mut **tx)
        .await?;
        if assigned.is_none() {
            return Ok(None);
        }
    }

    proof.checked_at = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut **tx)
        .await?;
    if let ExecutionMeasurement::Paid(snapshot) = &proof.measurement {
        let current = quota_lifecycle::current_go_snapshot_in_tx(
            tx,
            scope.owner,
            &op.binding.usage_source,
            proof.checked_at,
            quota_lifecycle::snapshot_max_age(limits),
        )
        .await?;
        if !current.is_ok_and(|current| current.snapshot == **snapshot) {
            return Ok(None);
        }
    }
    // Исходные разрешения уже сверены в revalidate_proved_authority_in_tx.
    // Ревизии маршрута нужны лишь до первой выдачи, лимит действует и дальше.
    if let Some(pin) = &selection
        && (!auto::available(tx, scope.owner, op.binding, Some(key.conversation)).await?
            || (matches!(purpose, Purpose::Delivery)
                && op.kind == "go_native_start"
                && generation == 1
                && !pin
                    .valid(tx, scope.owner, proof.approval.request_id, true)
                    .await?))
    {
        return Ok(None);
    }
    let decision = check_proved_operation_in_tx(
        tx,
        control,
        op.binding,
        proof,
        PaidProjection::CurrentWorkload,
        expected_minutes,
        selection.as_ref().map(|_| limits),
    )
    .await?;
    let proof = match decision {
        NewOperationDecision::Free(proof) | NewOperationDecision::Paid { proof, .. } => proof,
        NewOperationDecision::Denied(_) => return Ok(None),
    };
    let still_live = registry
        .native_catalog_snapshot(scope.owner, scope.machine, scope.control, scope.restore)
        .is_some_and(|live| {
            live.incarnation == proof.control.incarnation()
                && live.report_generation == proof.control.report_generation
        });
    Ok(still_live.then(|| ReservedEligibility {
        scope: proof.command_scope(),
        price: match &proof.measurement {
            ExecutionMeasurement::Free => ReservedPrice::Free,
            ExecutionMeasurement::Paid(snapshot) => {
                ReservedPrice::Paid(PaidValidity::new(proof.checked_at, snapshot, limits))
            }
        },
    }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferIntentResult {
    Recorded,
    AlreadyRecorded,
}

/// Сохранить исходное свидетельство возможной передачи. Результат служит
/// только учёту. Вызывающий отвечает за допуск по жизненному циклу операции.
/// Вызывать до замков очереди и исполнения в транзакции READ COMMITTED.
pub async fn record_transfer_intent_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    control: ExecutionControl,
    key: OperationKey<'_>,
    issuance_id: Uuid,
    limits: &LimitsConfig,
) -> Result<Option<TransferIntentResult>, ApprovalError> {
    let Some(op) = Operation::parse(key.command).filter(|op| op.running.is_none()) else {
        return Ok(None);
    };
    let (Ok(command_id), Ok(dispatch_attempt), Ok(source_profile_id)) = (
        key.command.command_id.parse::<Uuid>(),
        i32::try_from(key.command.dispatch_attempt),
        op.binding.source_profile_id.parse::<Uuid>(),
    ) else {
        return Ok(None);
    };
    if issuance_id.is_nil() || !valid_command(key.command) {
        return Ok(None);
    }
    // Удаление держит очередь до архива и каскада. Префикс берём до очереди,
    // а точный резерв и назначение перепроверяем после ожидания.
    if prove_execution_in_tx(tx, registry, control, op.binding, limits)
        .await?
        .is_none()
    {
        return Ok(None);
    }
    let open: Option<bool> = sqlx::query_scalar(
        "select not closed from queue_state where conversation_id=$1 for update",
    )
    .bind(key.conversation)
    .fetch_optional(&mut **tx)
    .await?;
    if open != Some(true) {
        return Ok(None);
    }
    let available: Option<Uuid> = sqlx::query_scalar(
        "select id from conversations where id=$1 and owner_id=$2 and trashed_at is null
          for no key update",
    )
    .bind(key.conversation)
    .bind(control.scope().owner)
    .fetch_optional(&mut **tx)
    .await?;
    if available.is_none() {
        return Ok(None);
    }
    let Some(ReservedEligibility { scope, .. }) =
        check_reserved_eligibility_in_tx(tx, registry, control, key, limits).await?
    else {
        return Ok(None);
    };
    let report_generation = scope.report_generation.to_string();
    let inserted = sqlx::query(
        "insert into go_native_transfer_intents
            (command_id,issuance_id,dispatch_attempt,connection_id,control_incarnation,
             report_generation,restore_generation,source_profile_id)
         values($1,$2,$3,$4,$5,$6::text::numeric,$7,$8)
         on conflict do nothing",
    )
    .bind(command_id)
    .bind(issuance_id)
    .bind(dispatch_attempt)
    .bind(scope.connection)
    .bind(scope.incarnation)
    .bind(&report_generation)
    .bind(scope.restore)
    .bind(source_profile_id)
    .execute(&mut **tx)
    .await?;
    if inserted.rows_affected() == 1 {
        return Ok(Some(TransferIntentResult::Recorded));
    }

    let existing: Option<(Uuid, i32, Uuid, Uuid, String, Uuid, Uuid)> = sqlx::query_as(
        "select issuance_id,dispatch_attempt,connection_id,control_incarnation,
                report_generation::text,restore_generation,source_profile_id
           from go_native_transfer_intents where command_id=$1",
    )
    .bind(command_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok((existing
        == Some((
            issuance_id,
            dispatch_attempt,
            scope.connection,
            scope.incarnation,
            report_generation,
            scope.restore,
            source_profile_id,
        )))
    .then_some(TransferIntentResult::AlreadyRecorded))
}
