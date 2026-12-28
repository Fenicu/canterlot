use std::time::Duration;

#[cfg(feature = "testkit")]
use canterlot_proto::release::ReleaseGates;
use canterlot_proto::{
    go_native_execution::valid_command,
    worker::v1::{Command, GoNativeExecutionBinding, GoNativeStart, StartExecution, command::Kind},
};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use tokio::time::Instant;
use utoipa::ToSchema;
use uuid::Uuid;

use super::{
    ApprovalError, ApprovalReceipt, ExecutionControl, ExecutionMeasurement, PairBinding, Scope,
    authority::OperationAuthority,
    binding_from_candidate, choices, load_active_approval, load_generation, lock_machine_in_tx,
    prove_execution_in_tx,
    reservation::{
        OperationKey, ReservationError,
        issuance::{
            PaidValidity, ReservedPrice, TransferIntentResult, check_reserved_eligibility_in_tx,
            record_transfer_intent_in_tx,
        },
        reserve_selected_in_tx,
    },
    resolve_live_candidate_with_incarnation,
};
use crate::{
    config::LimitsConfig,
    conversations::{self, NewConversation},
    executions,
    go_named::{GoPricing, NamedError},
    quota_lifecycle,
    session::{NativeCommandEnqueueError, NativeCommandScope, Registry},
};

mod resume;
pub(crate) use resume::reserve_resume_in_tx;

pub(crate) const CREATE_OPERATION: &str = "create_go_native";

/// Ручной выбор из обзора владельца. Метка относится к подписке.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct NativeStartBody {
    pub machine_id: Uuid,
    pub label: String,
    pub revision: String,
    pub harness: String,
    pub model: String,
    pub effort: String,
    pub permission_mode: String,
    pub workdir: String,
}

/// Область передаёт доверенный вызывающий после проверки владельца.
/// Выбор содержит только публичные имена и явное решение об одобрении.
pub struct NativeStartRequest<'a> {
    pub scope: Scope,
    pub operation_id: Uuid,
    pub approval_request_id: Uuid,
    pub profile: &'a str,
    pub harness: &'a str,
    pub model: &'a str,
    pub effort: &'a str,
    pub permission_mode: &'a str,
    pub workdir: &'a str,
}

#[derive(Debug, thiserror::Error)]
pub enum NativeStartError {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error(transparent)]
    Approval(#[from] ApprovalError),
    #[error(transparent)]
    Create(#[from] conversations::CreateError),
    #[error(transparent)]
    Execution(#[from] executions::ExecutionError),
    #[error(transparent)]
    Reserve(#[from] ReservationError),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Handoff {
    control: ExecutionControl,
    data_key: Uuid,
    conversation: Uuid,
    operation: Uuid,
    issuance: Uuid,
    manual_reading: Option<Box<ManualReading>>,
    authority: OperationAuthority,
}

impl Handoff {
    pub(crate) fn scope(&self) -> NativeCommandScope {
        self.control.command_scope()
    }

    pub(crate) fn data_key(&self) -> Uuid {
        self.data_key
    }
}

/// Билет создаётся только после подтверждения первого commit. Повтор,
/// потерянный ответ и запись намерения сами по себе билета не дают.
pub struct NativeStartTicket {
    registry: Registry,
    handoff: Handoff,
    frame: Command,
    started: executions::StartedExecution,
}

impl NativeStartTicket {
    pub fn conversation(&self) -> Uuid {
        self.handoff.conversation
    }

    pub fn execution(&self) -> &executions::StartedExecution {
        &self.started
    }

    pub(crate) fn delegate_launch(&self) -> super::lifecycle::delegate_input::Launch {
        super::lifecycle::delegate_input::Launch {
            control: self.handoff.control,
            data_key: self.handoff.data_key,
            conversation: self.handoff.conversation,
            operation: self.handoff.operation,
            authority: self.handoff.authority,
            frame: self.frame.clone(),
        }
    }

    pub fn enqueue(self) -> Result<(), NativeCommandEnqueueError> {
        self.registry
            .enqueue_go_native_start(self.handoff, self.frame)
    }
}

#[cfg(feature = "testkit")]
pub async fn reserve(
    pool: &PgPool,
    registry: &Registry,
    release: ReleaseGates,
    request: &NativeStartRequest<'_>,
    limits: &LimitsConfig,
) -> Result<Option<NativeStartTicket>, NativeStartError> {
    if !release.go_native_execution()
        || request.operation_id.is_nil()
        || request.approval_request_id.is_nil()
        || !matches!(request.harness, "pi" | "opencode")
        || request.permission_mode.is_empty()
    {
        return Ok(None);
    }
    let Some(control) = ExecutionControl::capture(registry, request.scope) else {
        return Ok(None);
    };
    let mut tx = crate::db::begin(pool).await?;
    conversations::lock_owner(&mut tx, request.scope.owner).await?;
    if !lock_machine_in_tx(&mut tx, request.scope.owner, request.scope.machine).await? {
        return Ok(None);
    }
    let result = reserve_start_in_tx(
        &mut tx,
        registry,
        control,
        request,
        StartOrigin::Owner(None),
        limits,
    )
    .await?;
    if result.is_some() {
        tx.commit().await?;
    }
    Ok(result)
}

pub(crate) async fn reserve_owner_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    owner: Uuid,
    restore: Uuid,
    choice: &NativeStartBody,
    limits: &LimitsConfig,
) -> Result<Option<NativeStartTicket>, NativeStartError> {
    let machine = choice.machine_id;
    conversations::lock_owner(tx, owner).await?;
    conversations::session_machine(tx, owner, machine).await?;
    if !lock_machine_in_tx(tx, owner, machine).await? {
        return Ok(None);
    }
    let Some(connection) = registry.connection_id(machine) else {
        return Ok(None);
    };
    let scope = Scope {
        owner,
        machine,
        control: connection,
        restore,
    };
    let Some(control) = ExecutionControl::capture(registry, scope) else {
        return Ok(None);
    };
    let Some(live) = registry
        .native_catalog_snapshot(owner, machine, connection, restore)
        .filter(|live| {
            live.incarnation == control.incarnation()
                && live.report_generation == control.report_generation
        })
    else {
        return Ok(None);
    };
    // Снимок каталога гарантирует единственность usage_source. Имя локального
    // профиля и решение владельца берём только из текущего состояния хаба.
    let Some(entry) = live
        .catalog
        .entries
        .iter()
        .find(|entry| entry.harness == choice.harness && entry.usage_source == choice.label)
    else {
        return Ok(None);
    };
    let Some(approval) =
        load_active_approval(tx, owner, machine, &entry.harness, &entry.profile_name).await?
    else {
        return Ok(None);
    };
    let request = NativeStartRequest {
        scope,
        operation_id: Uuid::now_v7(),
        approval_request_id: approval.request_id,
        profile: &entry.profile_name,
        harness: &choice.harness,
        model: &choice.model,
        effort: &choice.effort,
        permission_mode: &choice.permission_mode,
        workdir: &choice.workdir,
    };
    reserve_start_in_tx(
        tx,
        registry,
        control,
        &request,
        StartOrigin::Owner(Some(&choice.revision)),
        limits,
    )
    .await
}

pub(crate) struct DelegateStart<'a> {
    pub(crate) selected: Option<&'a super::auto::Selected>,
    pub(crate) scope: Scope,
    pub(crate) operation: Uuid,
    pub(crate) account: &'a str,
    pub(crate) harness: &'a str,
    pub(crate) model: &'a str,
    pub(crate) effort: Option<&'a str>,
    pub(crate) mode: &'a str,
    pub(crate) workdir: &'a str,
    pub(crate) parent: conversations::ParentLink,
    pub(crate) title: Option<String>,
    pub(crate) crunch: conversations::CrunchSetting,
}

pub(super) struct DelegateOrigin<'a> {
    selected: Option<&'a super::auto::Selected>,
    authority: OperationAuthority,
    parent: conversations::ParentLink,
    title: Option<String>,
    crunch: conversations::CrunchSetting,
}

pub(super) enum StartOrigin<'a> {
    Schedule {
        selected: Option<&'a super::auto::Selected>,
        authority: OperationAuthority,
        title: String,
        group: Option<Uuid>,
        epoch: Uuid,
        price: GoPricing,
    },
    Owner(Option<&'a str>),
    Auto(&'a super::auto::Selected),
    Resume(&'a resume::Previous),
    Delegate(DelegateOrigin<'a>),
}

pub(crate) async fn reserve_delegate_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    choice: DelegateStart<'_>,
    limits: &LimitsConfig,
) -> Result<Option<NativeStartTicket>, NativeStartError> {
    let scope = choice.scope;
    let Some(control) = ExecutionControl::capture(registry, scope) else {
        return Ok(None);
    };
    let Some(live) = registry
        .native_catalog_snapshot(scope.owner, scope.machine, scope.control, scope.restore)
        .filter(|live| {
            live.incarnation == control.incarnation()
                && live.report_generation == control.report_generation
        })
    else {
        return Ok(None);
    };
    let mut entries =
        live.catalog.entries.iter().filter(|entry| {
            entry.usage_source == choice.account && entry.harness == choice.harness
        });
    let Some(entry) = entries.next().filter(|_| entries.next().is_none()) else {
        return Ok(None);
    };
    let Some(model) = entry
        .models
        .iter()
        .find(|model| model.model == choice.model)
    else {
        return Ok(None);
    };
    let Some(approval) = load_active_approval(
        tx,
        scope.owner,
        scope.machine,
        &entry.harness,
        &entry.profile_name,
    )
    .await?
    else {
        return Ok(None);
    };
    let Some(grant_id) = super::authority::read_in_tx(tx, scope.owner, approval.request_id)
        .await?
        .and_then(|state| state.grant_id)
    else {
        return Ok(None);
    };
    let request = NativeStartRequest {
        scope,
        operation_id: choice.operation,
        approval_request_id: approval.request_id,
        profile: &entry.profile_name,
        harness: choice.harness,
        model: choice.model,
        effort: choice.effort.unwrap_or(&model.default_effort),
        permission_mode: choice.mode,
        workdir: choice.workdir,
    };
    if choice
        .selected
        .is_some_and(|s| s.pin.delegation != Some(grant_id))
    {
        return Ok(None);
    }
    let origin = StartOrigin::Delegate(DelegateOrigin {
        selected: choice.selected,
        authority: OperationAuthority::DirectDelegate {
            owner: scope.owner,
            sender: choice.parent.id,
            grant_id,
        },
        parent: choice.parent,
        title: choice.title,
        crunch: choice.crunch,
    });
    reserve_start_in_tx(tx, registry, control, &request, origin, limits).await
}

pub(super) async fn reserve_start_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    control: ExecutionControl,
    request: &NativeStartRequest<'_>,
    origin: StartOrigin<'_>,
    limits: &LimitsConfig,
) -> Result<Option<NativeStartTicket>, NativeStartError> {
    let Scope { owner, machine, .. } = request.scope;
    let Some(data_key) = registry.go_native_start_data(control.command_scope()) else {
        return Ok(None);
    };
    let used: bool = sqlx::query_scalar(
        "select exists(select 1 from go_native_reservations where owner_id=$1 and operation_id=$2)",
    )
    .bind(owner)
    .bind(request.operation_id)
    .fetch_one(&mut **tx)
    .await?;
    if used {
        return Ok(None);
    }
    let Some((pair, binding)) = derive_binding(tx, registry, control, request).await? else {
        return Ok(None);
    };
    let Some(proof) = prove_execution_in_tx(tx, registry, control, &binding, limits)
        .await?
        .filter(|proof| proof.control == control)
    else {
        return Ok(None);
    };
    let mut manual_reading = None;
    if matches!(origin, StartOrigin::Owner(Some(_)) | StartOrigin::Resume(_)) {
        let pricing = match proof.measurement {
            ExecutionMeasurement::Free => GoPricing::Free,
            ExecutionMeasurement::Paid(_) => GoPricing::Paid,
        };
        if let StartOrigin::Owner(Some(revision)) = &origin
            && *revision
                != choices::revision(
                    proof.approval.request_id,
                    proof.activation_epoch,
                    pricing,
                    request.model,
                )
        {
            return Ok(None);
        }
        if pricing == GoPricing::Paid {
            let reading = ManualReading {
                pair,
                approval: proof.approval,
            };
            if reading.deadline(tx, limits).await?.is_none() {
                return Ok(None);
            }
            manual_reading = Some(Box::new(reading));
        }
    }
    let selection = match &origin {
        StartOrigin::Auto(selected)
        | StartOrigin::Schedule {
            selected: Some(selected),
            ..
        }
        | StartOrigin::Delegate(DelegateOrigin {
            selected: Some(selected),
            ..
        }) => {
            if request.effort != selected.effort
                || binding != selected.binding
                || proof.activation_epoch != selected.activation_epoch
                || control != selected.control
            {
                return Ok(None);
            }
            Some(&selected.pin)
        }
        _ => None,
    };
    let previous = match &origin {
        StartOrigin::Resume(previous) => Some(*previous),
        _ => None,
    };
    let mut group_ids = Vec::new();
    let (actor, parent, title, crunch) = match origin {
        StartOrigin::Schedule {
            authority,
            title,
            group,
            epoch,
            price,
            ..
        } => {
            if proof.activation_epoch != epoch
                || binding.pricing != price.to_wire()
                || registry.native_input_data(control.command_scope()) != Some(data_key)
            {
                return Ok(None);
            }
            group_ids.extend(group);
            (authority, None, Some(title), Default::default())
        }
        StartOrigin::Owner(_) | StartOrigin::Auto(_) | StartOrigin::Resume(_) => (
            OperationAuthority::DirectOwner { owner },
            None,
            None,
            Default::default(),
        ),
        StartOrigin::Delegate(origin) => (
            origin.authority,
            Some(origin.parent),
            origin.title,
            origin.crunch,
        ),
    };
    let conversation = if let Some(previous) = previous {
        if !previous
            .prepare(tx, &binding, control, request.operation_id)
            .await?
        {
            return Ok(None);
        }
        previous.conversation
    } else {
        conversations::create_named_in_tx(
            tx,
            NewConversation {
                owner_id: owner,
                machine_id: machine,
                harness: binding.harness.clone(),
                workdir: request.workdir.to_owned(),
                model: binding.model.clone(),
                effort: request.effort.to_owned(),
                permission_mode: Some(request.permission_mode.to_owned()),
                instruction_profile: Some("clean".to_owned()),
                title,
                color: None,
                group_ids,
                crunch,
                start: false,
                resume_native_id: None,
                parent,
                worktree_source: None,
                branch_from: None,
                canonical_workdir: matches!(
                    actor,
                    OperationAuthority::Schedule {
                        grant_id: Some(_),
                        ..
                    }
                ),
            },
            limits.clone(),
            request.operation_id,
            registry,
            None,
            matches!(actor, OperationAuthority::DirectOwner { .. }),
        )
        .await?
        .conversation_id
    };
    let (started, mut start) = executions::prepare_go_native_start_in_tx(
        tx,
        owner,
        conversation,
        request.operation_id,
        parent.map(|parent| parent.id),
        previous.map(|previous| previous.native.as_str()),
    )
    .await?;
    if let Some(previous) = previous
        && !previous.matches(&started, &start)
    {
        return Ok(None);
    }
    if parent.is_some() {
        use crate::session::{
            CAPABILITY_MCP_SERVERS_V1, CAPABILITY_REMOTE_SPAWN_V1, CAPABILITY_SESSION_TOOLS_V1,
        };
        let Some(capabilities) =
            registry.capabilities_for_connection(machine, request.scope.control)
        else {
            return Ok(None);
        };
        let has = |name| capabilities.iter().any(|capability| capability == name);
        if !has(CAPABILITY_SESSION_TOOLS_V1)
            || (start.remote && !has(CAPABILITY_REMOTE_SPAWN_V1))
            || (start.delegate_mcp.is_some() && !has(CAPABILITY_MCP_SERVERS_V1))
        {
            return Ok(None);
        }
        start.capabilities = capabilities;
    } else if registry.native_compact_data(control.command_scope()) == Some(data_key) {
        // Сопровождение запоминает поддержку сжатия при запуске. Нативный
        // Start минует outbox, поэтому закрепляем её до записи конверта.
        start
            .capabilities
            .push(crate::session::CAPABILITY_COMPACT_V1.to_owned());
    }
    let frame = Command {
        command_id: started.command_id.to_string(),
        execution_id: started.execution_id.to_string(),
        execution_generation: started.generation as u64,
        dispatch_attempt: 1,
        kind: Some(Kind::GoNativeStart(GoNativeStart {
            binding: Some(binding),
            start: Some(start),
        })),
    };
    let key = OperationKey {
        conversation,
        operation_id: request.operation_id,
        command: &frame,
    };
    let issuance = Uuid::now_v7();
    if (previous.is_none() && started.generation != 1)
        || !reserve_selected_in_tx(tx, registry, control, key, actor, limits, selection)
            .await?
            .is_some_and(|reserved| reserved.assignment.is_none())
        || record_transfer_intent_in_tx(tx, registry, control, key, issuance, limits).await?
            != Some(TransferIntentResult::Recorded)
        || registry.go_native_start_data(control.command_scope()) != Some(data_key)
    {
        return Ok(None);
    }
    if previous.is_none() && parent.is_none() {
        conversations::emit_created_in_tx(tx, owner, conversation, request.operation_id).await?;
    }
    Ok(Some(NativeStartTicket {
        registry: registry.clone(),
        handoff: Handoff {
            control,
            data_key,
            conversation,
            operation: request.operation_id,
            issuance,
            manual_reading,
            authority: actor,
        },
        frame,
        started,
    }))
}

pub(super) async fn derive_binding(
    conn: &mut PgConnection,
    registry: &Registry,
    control: ExecutionControl,
    request: &NativeStartRequest<'_>,
) -> Result<Option<(PairBinding, GoNativeExecutionBinding)>, ApprovalError> {
    let scope = control.scope();
    let Some((candidate, incarnation)) =
        resolve_live_candidate_with_incarnation(conn, registry, scope, request.profile).await?
    else {
        return Ok(None);
    };
    if incarnation != control.incarnation()
        || candidate.harness != request.harness
        || !candidate.models.iter().any(|model| {
            model.model == request.model
                && model.efforts.iter().any(|effort| effort == request.effort)
        })
    {
        return Ok(None);
    }
    let Some(row) = load_generation(
        conn,
        scope.owner,
        scope.machine,
        &candidate.harness,
        &candidate.profile_name,
        false,
    )
    .await?
    else {
        return Ok(None);
    };
    let Some(pair) = binding_from_candidate(scope, incarnation, &candidate, row.generation) else {
        return Ok(None);
    };
    let Some(approval) = load_active_approval(
        conn,
        scope.owner,
        scope.machine,
        &pair.harness,
        &pair.profile_name,
    )
    .await?
    else {
        return Ok(None);
    };
    if !row.matches_binding(&pair)
        || !approval.matches_live_binding(&pair)
        || approval.request_id != request.approval_request_id
    {
        return Ok(None);
    }
    let price = match registry
        .named_authority()
        .resolve_price(conn, scope.owner, request.model)
        .await
    {
        Ok(price) => price,
        Err(NamedError::Db(error)) => return Err(error.into()),
        _ => return Ok(None),
    };
    let wire = GoNativeExecutionBinding {
        profile_name: pair.profile_name.clone(),
        harness: pair.harness.clone(),
        native_profile_id: pair.pins.native_profile_id.to_string(),
        native_revision: pair.pins.native_revision.to_string(),
        usage_source: pair.pins.usage_source.clone(),
        source_profile_id: pair.pins.source_profile_id.to_string(),
        source_binding_revision: pair.pins.source_binding_revision.to_string(),
        account_revision: pair.pins.account_revision,
        pair_generation: pair.pair_generation,
        approval_request_id: approval.request_id.to_string(),
        restore_generation: scope.restore.to_string(),
        target_machine_id: scope.machine.to_string(),
        model: request.model.to_owned(),
        pricing: price.to_wire(),
    };
    Ok(Some((pair, wire)))
}

#[derive(Debug, PartialEq, Eq)]
struct ManualReading {
    pair: PairBinding,
    approval: ApprovalReceipt,
}

impl ManualReading {
    async fn deadline(
        &self,
        conn: &mut PgConnection,
        limits: &LimitsConfig,
    ) -> Result<Option<Instant>, sqlx::Error> {
        let now = sqlx::query_scalar("select clock_timestamp()")
            .fetch_one(&mut *conn)
            .await?;
        let Ok(current) = quota_lifecycle::current_go_snapshot_in_tx(
            conn,
            self.pair.owner,
            &self.pair.pins.usage_source,
            now,
            quota_lifecycle::snapshot_max_age(limits),
        )
        .await?
        else {
            return Ok(None);
        };
        if !choices::named_reading(conn, &self.pair, &self.approval, Some(&current)).await? {
            return Ok(None);
        }
        PaidValidity::new(now, &current.snapshot, limits)
            .deadline(conn)
            .await
    }
}

/// Единственный читатель приватной очереди принимает решение под замками БД.
/// После этой границы нельзя считать невыдачу или отзыв уже переданного кадра
/// доказанными. История остаётся в исходном намерении и журналах.
pub(crate) async fn authorize_dequeue(
    pool: &PgPool,
    registry: &Registry,
    handoff: Handoff,
    command: &Command,
    limits: &LimitsConfig,
) -> bool {
    let scope = handoff.scope();
    if registry.go_native_start_data(scope) != Some(handoff.data_key) {
        return false;
    }
    let authorized = tokio::time::timeout(
        Duration::from_millis(1200),
        authorize_in_transaction(pool, registry, &handoff, command, limits),
    )
    .await;
    matches!(authorized, Ok(Ok(Some(deadline))) if Instant::now() < deadline)
        && registry.go_native_start_data(scope) == Some(handoff.data_key)
}

async fn authorize_in_transaction(
    pool: &PgPool,
    registry: &Registry,
    handoff: &Handoff,
    command: &Command,
    limits: &LimitsConfig,
) -> Result<Option<Instant>, ApprovalError> {
    let Some(Kind::GoNativeStart(body)) = &command.kind else {
        return Ok(None);
    };
    let (Some(start), Some(binding), Ok(execution), Ok(command_id)) = (
        &body.start,
        &body.binding,
        command.execution_id.parse::<Uuid>(),
        command.command_id.parse::<Uuid>(),
    ) else {
        return Ok(None);
    };
    let Ok(generation) = i64::try_from(command.execution_generation) else {
        return Ok(None);
    };
    if !valid_command(command)
        || command.dispatch_attempt != 1
        || (generation == 1) != start.native_conversation_id.is_empty()
        || (generation > 1 && !matches!(handoff.authority, OperationAuthority::DirectOwner { .. }))
    {
        return Ok(None);
    }

    let deadline = Instant::now() + Duration::from_millis(1200);
    let mut tx = crate::db::begin(pool).await?;
    sqlx::query("set local lock_timeout = '300ms'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("set local statement_timeout = '800ms'")
        .execute(&mut *tx)
        .await?;
    if prove_execution_in_tx(&mut tx, registry, handoff.control, binding, limits)
        .await?
        .is_none()
        || !lock_start_target(&mut tx, handoff, execution, generation, start).await?
    {
        return Ok(None);
    }
    let scope = handoff.scope();
    let (actor, initiator, grant) = handoff.authority.columns();
    let original: bool = sqlx::query_scalar(
        "select exists(
            select 1 from go_native_transfer_intents i
            join go_native_reservations r on r.command_id=i.command_id
             where i.command_id=$1 and i.issuance_id=$2 and i.connection_id=$3
               and i.control_incarnation=$4 and i.report_generation=$5::text::numeric
               and i.restore_generation=$6 and i.source_profile_id::text=$7
               and r.start_anchor and r.authority_actor=$8 and r.authority_initiator=$9
               and r.authority_grant_id is not distinct from $10 and r.authority_origin=$11 and i.dispatch_attempt=1
               and not exists(select 1 from go_native_journal_facts f where f.command_id=i.command_id)
               and not exists(select 1 from go_native_reservations other
                               where other.execution_id=r.execution_id and other.command_id<>r.command_id)
        )",
    )
    .bind(command_id)
    .bind(handoff.issuance)
    .bind(scope.connection)
    .bind(scope.incarnation)
    .bind(scope.report_generation.to_string())
    .bind(scope.restore)
    .bind(&binding.source_profile_id)
    .bind(actor)
    .bind(initiator)
    .bind(grant)
    .bind(handoff.authority.origin())
    .fetch_one(&mut *tx)
    .await?;
    if !original
        || !super::lifecycle::delegate_input::current_sender_in_tx(
            &mut tx,
            registry,
            handoff.authority,
            handoff.operation,
            handoff.conversation,
            limits,
        )
        .await?
    {
        return Ok(None);
    }
    if !matches!(handoff.authority, OperationAuthority::DirectOwner { .. }) {
        let pending: bool = sqlx::query_scalar(
            "select exists(select 1 from go_native_delegate_tasks
              where conversation_id=$1 and start_command_id=$2 and data_key=$3
                and state='pending' and deadline>clock_timestamp())",
        )
        .bind(handoff.conversation)
        .bind(command_id)
        .bind(handoff.data_key)
        .fetch_one(&mut *tx)
        .await?;
        if !pending {
            return Ok(None);
        }
    }
    let key = OperationKey {
        conversation: handoff.conversation,
        operation_id: handoff.operation,
        command,
    };
    let Some(eligibility) =
        check_reserved_eligibility_in_tx(&mut tx, registry, handoff.control, key, limits).await?
    else {
        return Ok(None);
    };
    let deadline = if let ReservedPrice::Paid(paid) = &eligibility.price {
        let Some(paid_deadline) = paid.deadline(&mut tx).await? else {
            return Ok(None);
        };
        deadline.min(paid_deadline)
    } else {
        deadline
    };
    let deadline = if let Some(reading) = &handoff.manual_reading {
        let Some(measured_deadline) = reading.deadline(&mut tx, limits).await? else {
            return Ok(None);
        };
        deadline.min(measured_deadline)
    } else {
        deadline
    };
    if eligibility.scope != scope
        || registry.go_native_start_data(scope) != Some(handoff.data_key)
        || Instant::now() >= deadline
    {
        return Ok(None);
    }
    tx.commit().await?;
    Ok(Some(deadline))
}

async fn lock_start_settings(
    tx: &mut Transaction<'_, Postgres>,
    scope: NativeCommandScope,
    conversation: Uuid,
    start: &StartExecution,
) -> Result<bool, sqlx::Error> {
    let roots: Option<serde_json::Value> = sqlx::query_scalar(
        "select m.allowed_roots from conversations c
            join machines m on m.id=c.machine_id
            join machine_harnesses h on h.machine_id=m.id and h.harness=c.harness
          where c.id=$1 and c.owner_id=$2 and c.machine_id=$3 and c.trashed_at is null
            and c.harness=$4 and c.model=$5 and c.effort=$6 and c.permission_mode=$7
            and c.workdir=$8 and c.instruction_profile='clean' and c.pending_settings='{}'::jsonb
            and h.permission_modes ? $7
          for no key update of c",
    )
    .bind(conversation)
    .bind(scope.owner)
    .bind(scope.machine)
    .bind(&start.harness)
    .bind(&start.model)
    .bind(&start.effort)
    .bind(&start.permission_mode)
    .bind(&start.workdir)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(roots.is_some_and(|roots| conversations::workdir_allowed(&start.workdir, &roots)))
}

async fn lock_start_target(
    tx: &mut Transaction<'_, Postgres>,
    handoff: &Handoff,
    execution: Uuid,
    generation: i64,
    start: &StartExecution,
) -> Result<bool, sqlx::Error> {
    let scope = handoff.scope();
    let conversation = handoff.conversation;
    let open: Option<bool> = sqlx::query_scalar(
        "select not closed and pause_reasons='[]'::jsonb from queue_state
          where conversation_id=$1 for update",
    )
    .bind(conversation)
    .fetch_optional(&mut **tx)
    .await?;
    if open != Some(true) {
        return Ok(false);
    }
    if !lock_start_settings(tx, scope, conversation, start).await? {
        return Ok(false);
    }
    if start.isolate_mcp {
        let current: Option<Vec<String>> =
            sqlx::query_scalar("select delegate_mcp_servers from machines where id=$1")
                .bind(scope.machine)
                .fetch_one(&mut **tx)
                .await?;
        if current.as_ref()
            != start
                .delegate_mcp
                .as_ref()
                .map(|delegation| &delegation.names)
        {
            return Ok(false);
        }
    }
    let created: Option<Uuid> = sqlx::query_scalar(
        "select id from executions where id=$1 and conversation_id=$2 and generation=$3
            and state='created' and outcome is null and native_conversation_id is not distinct from nullif($4,'')
            and not owner_stop_requested and not hibernate_requested
          for no key update",
    )
    .bind(execution)
    .bind(conversation)
    .bind(generation)
    .bind(&start.native_conversation_id)
    .fetch_optional(&mut **tx)
    .await?;
    if created.is_none() {
        return Ok(false);
    }
    sqlx::query("select go_native_lock_execution_mode($1)")
        .bind(execution)
        .execute(&mut **tx)
        .await?;
    let clean: bool = sqlx::query_scalar(
        "select not go_native_execution_conflicts($1)
            and not exists(select 1 from commands where execution_id=$1 and kind='stop_execution')
            and not exists(select 1 from journal_cursors where execution_id=$1)
            and not exists(select 1 from executions where conversation_id=$2 and generation>$3)
            and ($3>1 or not exists(select 1 from inputs where conversation_id=$2))",
    )
    .bind(execution)
    .bind(conversation)
    .bind(generation)
    .fetch_one(&mut **tx)
    .await?;
    Ok(clean
        && !crate::rewinds::model_work_blocked(tx, execution).await?
        && (generation == 1
            || resume::settled(
                tx,
                conversation,
                generation - 1,
                &start.native_conversation_id,
                false,
            )
            .await?))
}
