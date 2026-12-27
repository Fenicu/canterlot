use canterlot_proto::release::ReleaseGates;
use sqlx::{Postgres, Transaction};

use super::*;
use crate::{
    bus::EventBus,
    go_native_approval::{
        Scope as NativeScope,
        lifecycle::{delegate_input, owner_input},
        start::{self, DelegateStart, NativeStartTicket},
    },
    idempotency::{self, Begin},
};

pub(crate) const OPERATION: &str = "spawn_native_delegate";

#[derive(Clone, Copy)]
pub(crate) struct Runtime {
    pub(crate) restore: Uuid,
    pub(crate) release: ReleaseGates,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Receipt {
    pub(crate) answer: Value,
    pub(crate) sender_execution: Uuid,
    pub(crate) sender_machine: Uuid,
    pub(crate) admission_generation: Option<i64>,
    pub(crate) whitelist_revision: i64,
}

fn request_hash(args: &SpawnArgs, caller: &Caller) -> Vec<u8> {
    idempotency::request_hash(
        OPERATION,
        &(caller.conversation_id, caller.execution_id, args),
    )
}

fn receipt_key(call: Uuid) -> String {
    format!("native-spawn:{call}")
}

fn conflict() -> ToolError {
    ToolError::with_message(
        ToolErrorCode::InvalidArguments,
        "spawn retry differs from the original native delegate call",
    )
}

fn refused() -> ToolError {
    ToolError::with_message(
        ToolErrorCode::NoExecutorAvailable,
        "native Go delegation is unavailable for this selection",
    )
}

pub(super) async fn replay(
    tx: &mut PgConnection,
    registry: &Registry,
    caller: &Caller,
    args: &SpawnArgs,
    runtime: Runtime,
) -> Result<Option<Value>, ToolError> {
    if !runtime.release.go_native_execution() {
        return Ok(None);
    }
    match idempotency::lookup(
        tx,
        caller.owner_id,
        &receipt_key(caller.call_id),
        OPERATION,
        &request_hash(args, caller),
    )
    .await?
    {
        Begin::Replay(value) => {
            let mut receipt: Receipt = serde_json::from_value(value)
                .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
            let child = serde_json::from_value(receipt.answer["session_id"].clone())
                .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
            if access::target_or_self_in_tx(tx, caller.owner_id, caller.conversation_id, child)
                .await?
                .is_none()
            {
                return Err(ToolError::new(ToolErrorCode::SessionNotFound));
            }
            delegate_input::task::replay_status(tx, registry, child)
                .await?
                .apply(&mut receipt.answer);
            Ok(Some(receipt.answer))
        }
        Begin::Conflict => Err(conflict()),
        Begin::New => Ok(None),
    }
}

pub(crate) async fn load_receipt(
    conn: &mut PgConnection,
    owner: Uuid,
    call: Uuid,
) -> Result<Option<Receipt>, sqlx::Error> {
    let value: Option<Value> = sqlx::query_scalar(
        "select response from idempotency_keys where owner_id=$1 and key=$2 and operation=$3",
    )
    .bind(owner)
    .bind(receipt_key(call))
    .bind(OPERATION)
    .fetch_optional(conn)
    .await?;
    value
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| sqlx::Error::Decode(Box::new(error)))
}

pub(super) struct Prepared {
    ticket: NativeStartTicket,
    receipt: Value,
    launch: delegate_input::Launch,
}

impl Prepared {
    pub(super) async fn commit(
        self,
        tx: Transaction<'_, Postgres>,
        context: &ToolContext,
        runtime: Runtime,
    ) -> Result<Value, ToolError> {
        let context = owner_input::Context {
            pool: context.pool.clone(),
            registry: context.registry.clone(),
            limits: context.limits.clone(),
            release: runtime.release,
            restore: runtime.restore,
            shutdown: context.shutdown.clone(),
        };
        let notices = EventBus::local().subscribe();
        let mut answer = self.receipt;
        tx.commit().await?;
        let enqueued = !context.shutdown.is_cancelled() && self.ticket.enqueue().is_ok();
        if enqueued {
            tokio::spawn(async move {
                self.launch.submit(&context, notices, true).await;
            });
        } else {
            self.launch.submit(&context, notices, false).await;
            delegate_input::task::Status::Held.apply(&mut answer);
        }
        Ok(answer)
    }
}

pub(super) async fn prepare(
    tx: &mut Transaction<'_, Postgres>,
    context: &ToolContext,
    caller: &Caller,
    args: &SpawnArgs,
    runtime: Runtime,
) -> Result<Option<Prepared>, ToolError> {
    let (Some(harness), Some(model), Some(intent)) = (&args.harness, &args.model, &args.go_intent)
    else {
        return Ok(None);
    };
    let Some(account) = intent
        .account
        .as_deref()
        .filter(|_| intent.kind == GoIntentKind::Explicit)
    else {
        return Ok(None);
    };
    if !runtime.release.go_native_execution()
        || spawn_queue::find_by_call(tx, caller.owner_id, caller.call_id)
            .await?
            .is_some()
    {
        return Ok(None);
    }
    let remote = resolve_machine(tx, caller, args.machine.as_deref()).await?;
    let machine = remote.unwrap_or(caller.machine_id);
    let connection = context.registry.connection_id(machine);
    let live_choice = connection
        .and_then(|connection| {
            context.registry.native_catalog_snapshot(
                caller.owner_id,
                machine,
                connection,
                runtime.restore,
            )
        })
        .is_some_and(|live| {
            live.catalog
                .entries
                .iter()
                .any(|entry| entry.usage_source == account && entry.harness == *harness)
        });
    let known_native: bool = sqlx::query_scalar(
        "select exists(select 1 from go_native_pair_generations
          where owner_id=$1 and machine_id=$2 and harness=$3 and usage_source=$4)
          or exists(select 1 from go_native_owner_approvals
          where owner_id=$1 and machine_id=$2 and harness=$3 and usage_source=$4)",
    )
    .bind(caller.owner_id)
    .bind(machine)
    .bind(harness)
    .bind(account)
    .fetch_one(&mut **tx)
    .await?;
    if !live_choice && !known_native {
        return Ok(None);
    }
    let used: bool = sqlx::query_scalar(
        "select exists(select 1 from go_native_reservations
                       where owner_id=$1 and operation_id=$2)",
    )
    .bind(caller.owner_id)
    .bind(caller.call_id)
    .fetch_one(&mut **tx)
    .await?;
    if used {
        return Err(conflict());
    }
    if !args.attachment_ids.is_empty() {
        return Err(ToolError::new(ToolErrorCode::AttachmentNotAvailable));
    }
    if args.isolated == Some(true)
        || args
            .preset
            .as_deref()
            .is_some_and(|preset| preset != DEFAULT_PRESET)
        || args
            .nudge
            .as_ref()
            .is_some_and(|nudge| nudge != &Value::Bool(false))
        || args.plan_task.is_some()
        || args.watchdog_minutes.is_some()
    {
        return Err(ToolError::with_message(
            ToolErrorCode::InvalidArguments,
            "native Go delegates require a fresh session with clean instructions and a text brief",
        ));
    }
    let connection = connection.ok_or_else(refused)?;
    // Одинаковая метка двух разных способов запуска не удостоверяет выбор профиля.
    if crate::go_declarations::load_launch_set_in_tx(
        tx,
        caller.owner_id,
        machine,
        connection,
        runtime.restore,
        harness,
        account,
    )
    .await?
    .is_some_and(|set| set.models.iter().any(|entry| entry == model))
    {
        return Err(refused());
    }
    refuse_runner(tx, remote).await?;
    let admission_generation = if remote.is_some() {
        Some(admit_remote_in_tx(tx, caller.owner_id, machine, None).await?)
    } else {
        None
    };
    if !context
        .registry
        .has_capability(caller.machine_id, CAPABILITY_SESSION_TOOLS_V1)
        || !context
            .registry
            .has_capability(machine, CAPABILITY_SESSION_TOOLS_V1)
    {
        return Err(ToolError::new(ToolErrorCode::CapabilityMissing));
    }
    let parent = access::caller_in_tx(tx, caller.owner_id, caller.conversation_id).await?;
    check_parent_domain(&parent)?;
    if parent.spawn_depth >= context.config.max_spawn_depth as i32 {
        return Err(ToolError::new(ToolErrorCode::SpawnDepthExceeded));
    }
    let depth = access::current_depth(tx, parent.id).await?;
    access::check_depth(&context.config, depth + 1)?;
    let catalog = Catalog::load(tx, machine, harness).await?;
    let ChildMode {
        mode,
        wider_than_parent,
    } = resolve_mode(
        &parent.harness,
        parent_mode(&parent.permission_mode, parent.pending_mode.as_deref()),
        harness,
        args.permission_mode.as_deref(),
        remote.is_some(),
    )?;
    let (list, whitelist_revision) = whitelist::view_with_revision(tx, caller.owner_id).await?;
    if wider_than_parent
        || !whitelist::allows(
            &list.entries,
            harness,
            model,
            catalog.first_model().unwrap_or_default(),
        )
    {
        return Err(ToolError::with_message(
            ToolErrorCode::PermissionModeTooWide,
            "native Go delegation requires the existing spawn permissions and model whitelist",
        ));
    }
    if !catalog.has_mode(&mode) {
        return Err(invalid());
    }
    let place = place_for(
        tx,
        parent.id,
        caller.machine_id,
        machine,
        args.workdir.as_deref(),
    )
    .await?;
    let (workdir, _) = resolve_workdir(args.workdir.as_deref(), false, &place)?;
    let (enabled, resume_text) =
        sqlx::query_as("select crunch_enabled,crunch_resume_text from conversations where id=$1")
            .bind(parent.id)
            .fetch_one(&mut **tx)
            .await?;
    let now = Utc::now();
    if access::rate_state(tx, &context.config, parent.id, now)
        .await?
        .blocked
    {
        return Err(ToolError::new(ToolErrorCode::RateLimited));
    }
    let guard = guard::check_in_tx(
        tx,
        caller.owner_id,
        machine,
        Some(parent.id),
        &context.guards,
        now,
    )
    .await?;
    if spawn_queue::remote_block(&context.registry, machine, remote).is_some()
        || guard.blocked()
        || spawn_queue::child_block(tx, &context.config, parent.id, now, now)
            .await?
            .is_some()
    {
        return Err(ToolError::with_message(
            ToolErrorCode::MachineBusy,
            "native Go delegation requires an immediate spawn slot",
        ));
    }
    let ticket = start::reserve_delegate_in_tx(
        tx,
        &context.registry,
        DelegateStart {
            scope: NativeScope {
                owner: caller.owner_id,
                machine,
                control: connection,
                restore: runtime.restore,
            },
            operation: caller.call_id,
            account,
            harness,
            model,
            effort: args.effort.as_deref(),
            mode: &mode,
            workdir: &workdir,
            parent: ParentLink {
                id: parent.id,
                spawn_depth: parent.spawn_depth + 1,
            },
            title: args.title.clone(),
            crunch: CrunchSetting {
                enabled,
                resume_text,
            },
        },
        &context.limits,
    )
    .await
    .map_err(start_error)?
    .ok_or_else(refused)?;
    send::lock_queue(tx, parent.id).await?;
    if spawn_queue::parent_stopped_in_tx(tx, parent.id).await? {
        return Err(ToolError::new(ToolErrorCode::ConversationClosed));
    }
    let child = ticket.conversation();
    sqlx::query("update conversations set spawn_caller_go_intent=$2 where id=$1")
        .bind(child)
        .bind(json!(intent))
        .execute(&mut **tx)
        .await?;
    if args.subscribe {
        subs::subscribe_in_tx(tx, caller.owner_id, parent.id, child, depth).await?;
    }
    let machine_name = match remote {
        Some(machine) => Some(machine_name(tx, machine).await?),
        None => None,
    };
    let mut answer = started_answer(
        child,
        model,
        &mode,
        None,
        args.subscribe,
        machine_name.as_deref(),
        Some((account, true)),
    );
    delegate_input::task::Status::PendingStart.apply(&mut answer);
    let receipt = json!(Receipt {
        answer: answer.clone(),
        sender_execution: caller.execution_id,
        sender_machine: caller.machine_id,
        admission_generation,
        whitelist_revision,
    });
    if !idempotency::record(
        tx,
        caller.owner_id,
        &receipt_key(caller.call_id),
        OPERATION,
        &request_hash(args, caller),
        &receipt,
        None,
    )
    .await?
    {
        return Err(conflict());
    }
    let launch = ticket.delegate_launch();
    launch.stage(tx, &args.brief, depth + 1).await?;
    // Проекция родителя держит его очередь до записи в общий список.
    // Счётчик списка берём после очереди, чтобы не ждать их в обратном порядке.
    conversations::emit_created_in_tx(tx, caller.owner_id, child, caller.call_id).await?;
    Ok(Some(Prepared {
        ticket,
        receipt: answer,
        launch,
    }))
}

fn start_error(error: start::NativeStartError) -> ToolError {
    match error {
        start::NativeStartError::Create(error) => create_error(error),
        start::NativeStartError::Db(error)
        | start::NativeStartError::Execution(crate::executions::ExecutionError::Db(error))
        | start::NativeStartError::Approval(crate::go_native_approval::ApprovalError::Db(error)) => {
            error.into()
        }
        _ => refused(),
    }
}

#[derive(sqlx::FromRow)]
struct SenderTarget {
    parent_harness: String,
    parent_mode: String,
    next_parent_mode: Option<String>,
    machine: Uuid,
    harness: String,
    model: String,
    mode: String,
    workdir: String,
    allowed_roots: Value,
    first_model: Option<String>,
}

pub(crate) async fn sender_allowed(
    conn: &mut PgConnection,
    registry: &Registry,
    owner: Uuid,
    sender: Uuid,
    operation: Uuid,
    child: Uuid,
) -> Result<bool, sqlx::Error> {
    let Some(receipt) = load_receipt(conn, owner, operation).await? else {
        return Ok(false);
    };
    if receipt.answer["session_id"] != json!(child)
        || !registry.has_capability(receipt.sender_machine, CAPABILITY_SESSION_TOOLS_V1)
    {
        return Ok(false);
    }
    // Stop обязан отметить именно это исполнение. Замок строки удерживает
    // флаг до решения, а проекция активности может занять очередь родителя.
    // Под замками ребёнка встречного ожидания быть не должно.
    let mut guard = sqlx::Connection::begin(conn).await?;
    let parent_execution = sqlx::query_scalar::<_, Uuid>(
        "select e.id from executions e
          join conversations p on p.id=e.conversation_id
          join conversations c on c.parent_conversation_id=p.id
          where c.id=$1 and p.id=$2 and c.owner_id=$3 and p.owner_id=$3
            and p.machine_id=$4 and e.id=$5
          for share of e nowait",
    )
    .bind(child)
    .bind(sender)
    .bind(owner)
    .bind(receipt.sender_machine)
    .bind(receipt.sender_execution)
    .fetch_optional(&mut *guard)
    .await;
    match parent_execution {
        Ok(Some(_)) => guard.commit().await?,
        Ok(None) => return Ok(false),
        Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("55P03") => {
            guard.rollback().await?;
            return Ok(false);
        }
        Err(error) => return Err(error),
    }

    let target: Option<SenderTarget> = sqlx::query_as(
        "select p.harness as parent_harness,p.permission_mode as parent_mode,
                p.pending_settings->>'permission_mode' as next_parent_mode,
                c.machine_id as machine,c.harness,c.model,c.permission_mode as mode,
                c.workdir,m.allowed_roots,h.models->0->>'id' as first_model
           from conversations c join conversations p on p.id=c.parent_conversation_id
           join executions e on e.conversation_id=p.id
           join queue_state q on q.conversation_id=p.id
           join machines m on m.id=c.machine_id
           join machine_harnesses h on h.machine_id=m.id and h.harness=c.harness
          where c.id=$1 and p.id=$2 and c.owner_id=$3 and p.owner_id=$3
            and p.machine_id=$4 and e.id=$5
            and e.state not in ('stopped','failed') and e.outcome is null
            and not e.owner_stop_requested and not e.hibernate_requested
            and not exists(select 1 from executions newer
                           where newer.conversation_id=p.id and newer.generation>e.generation)
            and not q.closed and not (q.pause_reasons @> '[{\"reason\":\"user_stop\"}]'::jsonb)
            and c.trashed_at is null and p.trashed_at is null
            and p.memory_domain=c.memory_domain
            and h.permission_modes ? c.permission_mode",
    )
    .bind(child)
    .bind(sender)
    .bind(owner)
    .bind(receipt.sender_machine)
    .bind(receipt.sender_execution)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(target) = target else {
        return Ok(false);
    };
    let remote = target.machine != receipt.sender_machine;
    let (list, revision) = whitelist::view_with_revision(conn, owner).await?;
    let allowed = revision == receipt.whitelist_revision
        && whitelist::allows(
            &list.entries,
            &target.harness,
            &target.model,
            target.first_model.as_deref().unwrap_or_default(),
        )
        && registry.has_capability(target.machine, CAPABILITY_SESSION_TOOLS_V1)
        && conversations::workdir_allowed(&target.workdir, &target.allowed_roots)
        && resolve_mode(
            &target.parent_harness,
            parent_mode(&target.parent_mode, target.next_parent_mode.as_deref()),
            &target.harness,
            Some(&target.mode),
            remote,
        )
        .is_ok_and(|mode| !mode.wider_than_parent);
    if !allowed {
        return Ok(false);
    }
    if remote
        && admit_remote_in_tx(conn, owner, target.machine, receipt.admission_generation)
            .await
            .is_err()
    {
        return Ok(false);
    }
    match crate::memory::child_scope(conn, sender, &target.workdir, target.machine).await {
        Ok((Some(_), _)) => Ok(true),
        Ok((None, _)) | Err(crate::memory::ScopeError::DomainMismatch) => Ok(false),
        Err(crate::memory::ScopeError::Db(error)) => Err(error),
    }
}
