//! Ручная пара или перечень разрешённых вариантов для нового чата по расписанию.
//! Имя подписки без сохранённого выбора не даёт прав на нативный запуск.

use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, Postgres, Transaction, types::Json};
use uuid::Uuid;

use super::{
    ApprovalError, ExecutionControl, NewOperationDecision, Scope, approved_pair_in_tx,
    authority::OperationAuthority, auto, eligibility::check_new_turn_in_tx,
    proof::verified_activation_in_tx, start,
};
use crate::{
    config::LimitsConfig,
    go_accounts, go_declarations,
    go_named::{GoPricing, NamedError},
    go_usage, quota_lifecycle,
    schedules::{
        self, Schedule, ScheduleError, ScheduleGoIntent, ScheduleRun, ScheduleTarget,
        go::{self, GoScheduleError, NamedRuntime},
    },
    session::Registry,
    session_tools::{routing, whitelist},
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Choice {
    owner: Uuid,
    machine: Uuid,
    task: String,
    expected_minutes: i64,
    level: Option<String>,
    pub harness: String,
    pub model: String,
    pub effort: String,
    pub mode: String,
    workdir: String,
    pub account: String,
    profile: String,
    approval: Uuid,
    epoch: Uuid,
    pub price: GoPricing,
    grant: Option<Uuid>,
}

mod approved;
pub(crate) mod preview;
use approved::Approved;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum Saved {
    Manual(Box<Choice>),
    Auto(Box<Approved>),
}

impl Saved {
    pub(crate) fn matches_target(&self, target: &ScheduleTarget) -> bool {
        match self {
            Self::Manual(choice) => choice.matches_target(target),
            Self::Auto(set) => set.matches_target(target),
        }
    }
}

fn refused() -> ScheduleError {
    ScheduleError::Invalid("native_go_choice_unavailable")
}

fn unavailable() -> GoScheduleError {
    GoScheduleError::Policy("native_go_choice_unavailable".into())
}

pub(crate) async fn saved(
    conn: &mut PgConnection,
    owner: Uuid,
    id: Uuid,
) -> Result<Option<Json<Saved>>, sqlx::Error> {
    sqlx::query_scalar("select go_native_choice from schedules where id=$1 and owner_id=$2")
        .bind(id)
        .bind(owner)
        .fetch_one(conn)
        .await
}

/// Выбор выполняется только при явном сохранении. При повторной проверке
/// сравниваем весь результат, включая поколение допуска и цену.
pub(crate) async fn select(
    conn: &mut PgConnection,
    registry: Option<&Registry>,
    owner: Uuid,
    target: &ScheduleTarget,
    intent: &ScheduleGoIntent,
    agent: bool,
) -> Result<Option<Json<Saved>>, ScheduleError> {
    if *intent == ScheduleGoIntent::NativeAuto {
        let registry = registry
            .filter(|r| r.schedule_release.go_native_execution())
            .ok_or_else(refused)?;
        let set = Approved::capture(conn, registry, owner, target, agent).await?;
        return Ok(Some(Json(Saved::Auto(Box::new(set)))));
    }
    let (Some(registry), ScheduleGoIntent::Explicit(account)) = (
        registry.filter(|r| r.schedule_release.go_native_execution()),
        intent,
    ) else {
        return Ok(None);
    };
    Ok(inspect(conn, registry, owner, target, account, agent, None)
        .await?
        .map(|(choice, _)| Json(Saved::Manual(Box::new(choice)))))
}

async fn inspect(
    conn: &mut PgConnection,
    registry: &Registry,
    owner: Uuid,
    target: &ScheduleTarget,
    account: &str,
    agent: bool,
    index: Option<usize>,
) -> Result<Option<(Choice, super::PairBinding)>, ScheduleError> {
    let ScheduleTarget::NewSession {
        machine_id,
        workdir,
        route: Some(route),
        executor: None,
        permission_mode,
        preset,
        ..
    } = target
    else {
        return Ok(None);
    };
    let machine = *machine_id;
    let (policy, _) = routing::load_policy(conn, owner).await?;
    let Some(task) = policy.task_types.get(&route.task_type) else {
        return Ok(None);
    };
    let candidate = match (index, task.candidates.as_slice()) {
        (None, [candidate]) => candidate,
        (Some(index), candidates) => candidates.get(index).ok_or_else(refused)?,
        _ => return Ok(None),
    };
    let harness = &candidate.harness;
    let model = &candidate.model;
    if !matches!(harness.as_str(), "pi" | "opencode") || !model.starts_with("opencode-go/") {
        return Ok(None);
    }
    let restore: Option<Uuid> = sqlx::query_scalar("select restore_generation from installation")
        .fetch_optional(&mut *conn)
        .await?;
    let scope = registry
        .connection_id(machine)
        .zip(restore)
        .map(|(control, restore)| Scope {
            owner,
            machine,
            control,
            restore,
        });
    let live = scope.and_then(|scope| {
        registry.native_catalog_snapshot(owner, machine, scope.control, scope.restore)
    });
    let mut entries = live
        .iter()
        .flat_map(|live| &live.catalog.entries)
        .filter(|entry| entry.usage_source == account && entry.harness == *harness);
    let Some(entry) = entries.next() else {
        let known: bool = sqlx::query_scalar(
            "select exists(select 1 from go_native_owner_approvals
               where owner_id=$1 and machine_id=$2 and harness=$3 and usage_source=$4)
             or exists(select 1 from go_native_pair_generations
               where owner_id=$1 and machine_id=$2 and harness=$3 and usage_source=$4)",
        )
        .bind(owner)
        .bind(machine)
        .bind(harness)
        .bind(account)
        .fetch_one(conn)
        .await?;
        return if known { Err(refused()) } else { Ok(None) };
    };
    let scope = scope.ok_or_else(refused)?;
    if registry.is_shutting_down()
        || entries.next().is_some()
        || preset.as_deref().is_some_and(|p| p != "clean")
        || route.level.as_ref().is_some_and(|level| {
            candidate
                .levels
                .as_ref()
                .is_some_and(|levels| !levels.contains(level))
        })
        || candidate
            .go_intent
            .as_ref()
            .is_some_and(|value| value.account.as_deref() != Some(account))
        || routing::excluded_prefix(&candidate.exclude_workdirs, workdir).is_some()
        || go_declarations::load_launch_set_in_tx(
            conn,
            owner,
            machine,
            scope.control,
            scope.restore,
            harness,
            account,
        )
        .await?
        .is_some_and(|set| set.models.contains(model))
    {
        return Err(refused());
    }
    if agent {
        // Без области памяти новая корневая сессия не наследует изоляцию инициатора.
        let (domain, _) = crate::memory::root_scope(conn, machine, workdir).await?;
        if domain.is_none() || domain != crate::memory::path_domain(conn, machine, workdir).await? {
            return Err(refused());
        }
    }
    let models = entry
        .models
        .iter()
        .find(|m| m.model == *model)
        .ok_or_else(refused)?;
    let effort = routing::resolve_named_effort(
        model,
        &models.efforts,
        &models.default_effort,
        candidate.effort.as_deref(),
        route.level.as_deref(),
    )
    .map_err(|_| refused())?;
    let mode = permission_mode
        .as_deref()
        .unwrap_or(crate::conversations::DEFAULT_PERMISSION_MODE);
    let catalogs = routing::load_catalogs(conn, machine).await?;
    let catalog = catalogs.get(harness).ok_or_else(refused)?;
    if !catalog.has_mode(mode)
        || (agent && !matches!(mode, "ask" | "read_only"))
        || !whitelist::allows(
            &whitelist::view(conn, owner).await?.entries,
            harness,
            model,
            catalog.first_model().unwrap_or_default(),
        )
    {
        return Err(refused());
    }
    let (binding, receipt) = approved_pair_in_tx(conn, registry, scope, &entry.profile_name)
        .await
        .map_err(|ApprovalError::Db(error)| error)?
        .ok_or_else(refused)?;
    let activation = go_usage::load_named_activation_in_tx(conn, owner, account)
        .await?
        .ok_or_else(refused)?;
    let (epoch, _) = verified_activation_in_tx(conn, scope, account, &activation)
        .await?
        .ok_or_else(refused)?;
    let price = registry
        .named_authority()
        .resolve_price(conn, owner, model)
        .await
        .map_err(|error| match error {
            NamedError::Db(error) => ScheduleError::Db(error),
            _ => refused(),
        })?;
    let grant = if agent {
        let grant = sqlx::query_scalar::<_, Uuid>(
            "select delegation_grant_id from go_native_owner_approvals
              where owner_id=$1 and request_id=$2 and state='active' and delegation_grant_id is not null",
        )
        .bind(owner)
        .bind(receipt.request_id)
        .fetch_optional(conn)
        .await?;
        Some(grant.ok_or_else(refused)?)
    } else {
        None
    };
    Ok(Some((
        Choice {
            owner,
            machine,
            task: route.task_type.clone(),
            expected_minutes: task.expected_minutes,
            level: route.level.clone(),
            harness: harness.clone(),
            model: model.clone(),
            effort,
            mode: mode.into(),
            workdir: workdir.clone(),
            account: account.to_owned(),
            profile: entry.profile_name.clone(),
            approval: receipt.request_id,
            epoch,
            price,
            grant,
        },
        binding,
    )))
}

impl Choice {
    /// При правке без нового выбора сверяем только поля самой цели.
    /// Для переименования или смены времени живой каталог не нужен.
    pub(crate) fn matches_target(&self, target: &ScheduleTarget) -> bool {
        let ScheduleTarget::NewSession {
            machine_id,
            workdir,
            route: Some(route),
            executor: None,
            permission_mode,
            preset,
            ..
        } = target
        else {
            return false;
        };
        let mode = permission_mode
            .as_deref()
            .unwrap_or(crate::conversations::DEFAULT_PERMISSION_MODE);
        *machine_id == self.machine
            && workdir == &self.workdir
            && route.task_type == self.task
            && route.level == self.level
            && mode == self.mode
            && matches!(preset.as_deref(), None | Some("clean"))
    }

    fn request(&self, scope: Scope, run: Uuid) -> start::NativeStartRequest<'_> {
        start::NativeStartRequest {
            scope,
            operation_id: run,
            approval_request_id: self.approval,
            profile: &self.profile,
            harness: &self.harness,
            model: &self.model,
            effort: &self.effort,
            permission_mode: &self.mode,
            workdir: &self.workdir,
        }
    }

    async fn check_rules(
        &self,
        conn: &mut PgConnection,
        limits: &LimitsConfig,
        conversation: Option<Uuid>,
    ) -> Result<(), GoScheduleError> {
        let (policy, _) = routing::load_policy(conn, self.owner).await?;
        if let Some(max) = policy
            .max_parallel
            .get(&format!("{}/{}", self.harness, self.model))
        {
            // При выдаче сам проверяемый ввод уже занимает одно место.
            let others = go_accounts::active_parallel_turns_in_tx(
                conn,
                self.owner,
                &self.harness,
                &self.model,
                &self.account,
                conversation,
            )
            .await?;
            if others >= u64::try_from(*max).unwrap_or_default() {
                return Err(GoScheduleError::Window(
                    serde_json::json!({"reason":"parallel_busy"}),
                ));
            }
        }
        let now = sqlx::query_scalar("select clock_timestamp()")
            .fetch_one(&mut *conn)
            .await?;
        if let Ok(reading) = quota_lifecycle::current_go_snapshot_in_tx(
            conn,
            self.owner,
            &self.account,
            now,
            quota_lifecycle::snapshot_max_age(limits),
        )
        .await?
        {
            let sample = reading.snapshot;
            let rules = go::schedule_rules(conn, self.owner, limits).await?;
            let windows =
                [("five_hour", &sample.rolling), ("weekly", &sample.weekly)].map(|(key, value)| {
                    (
                        key,
                        Some(go_accounts::schedule_window_reading(
                            value,
                            sample.hub_started_at,
                        )),
                    )
                });
            if let Some((window, remaining)) =
                routing::schedule_window_verdict(windows, rules, now).red
            {
                return Err(GoScheduleError::Window(
                    serde_json::json!({"reason":"red_window","window":window,"remaining_pct":remaining,"provider":"opencode","account":self.account}),
                ));
            }
        }
        Ok(())
    }
}

pub(crate) struct Plan {
    pub choice: Choice,
    pub selected: Option<auto::Selected>,
    control: ExecutionControl,
}

pub(crate) async fn plan(
    tx: &mut Transaction<'_, Postgres>,
    runtime: &NamedRuntime<'_>,
    schedule: &Schedule,
    intent: &ScheduleGoIntent,
    agent: bool,
    run: Uuid,
) -> Result<Option<Plan>, GoScheduleError> {
    let owner = schedule.owner_id;
    let choice = match (saved(tx, owner, schedule.id).await?, intent) {
        (Some(Json(Saved::Auto(set))), ScheduleGoIntent::NativeAuto) => {
            return Box::pin(set.plan(tx, runtime, schedule, agent))
                .await
                .map(Some);
        }
        (Some(Json(Saved::Manual(choice))), ScheduleGoIntent::Explicit(_)) => *choice,
        (None, ScheduleGoIntent::NativeAuto) | (Some(_), _) => return Err(unavailable()),
        (None, _) => return Ok(None),
    };
    let Some(Json(live)) = select(
        tx,
        Some(runtime.registry),
        owner,
        &schedule.target,
        intent,
        agent,
    )
    .await
    .map_err(|_| unavailable())?
    else {
        return Err(unavailable());
    };
    if !matches!(live, Saved::Manual(value) if *value == choice) {
        return Err(unavailable());
    }
    let ctx = go::named_context(tx, runtime, choice.machine).await?;
    let scope = Scope {
        owner,
        machine: choice.machine,
        control: ctx.connection_id,
        restore: ctx.restore_generation,
    };
    let control = ExecutionControl::capture(runtime.registry, scope).ok_or_else(unavailable)?;
    let (_, binding) =
        start::derive_binding(tx, runtime.registry, control, &choice.request(scope, run))
            .await
            .map_err(|_| unavailable())?
            .ok_or_else(unavailable)?;
    let decision = check_new_turn_in_tx(
        tx,
        runtime.registry,
        control,
        &binding,
        runtime.limits,
        choice.expected_minutes,
    )
    .await
    .map_err(|_| unavailable())?;
    let proof = match decision {
        NewOperationDecision::Paid { proof, .. } | NewOperationDecision::Free(proof) => proof,
        NewOperationDecision::Denied(_) => {
            return Err(GoScheduleError::Window(
                serde_json::json!({"reason":"native_quota"}),
            ));
        }
    };
    if proof.activation_epoch != choice.epoch
        || binding.pricing != choice.price.to_wire()
        || runtime
            .registry
            .native_input_data(control.command_scope())
            .is_none()
    {
        return Err(unavailable());
    }
    choice.check_rules(tx, runtime.limits, None).await?;
    Ok(Some(Plan {
        choice,
        control,
        selected: None,
    }))
}

impl Plan {
    pub(crate) async fn reserve(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        runtime: &NamedRuntime<'_>,
        schedule: &Schedule,
        run: &ScheduleRun,
    ) -> Result<start::NativeStartTicket, GoScheduleError> {
        let ScheduleTarget::NewSession { group_id, .. } = schedule.target else {
            return Err(unavailable());
        };
        let origin = start::StartOrigin::Schedule {
            selected: self.selected.as_ref(),
            authority: OperationAuthority::Schedule {
                owner: schedule.owner_id,
                run: run.id,
                grant_id: self.choice.grant,
            },
            title: schedules::render_title(
                &schedule.title_template,
                &schedule.name,
                run.scheduled_at,
            ),
            group: group_id,
            epoch: self.choice.epoch,
            price: self.choice.price,
        };
        start::reserve_start_in_tx(
            tx,
            runtime.registry,
            self.control,
            &self.choice.request(self.control.scope(), run.id),
            origin,
            runtime.limits,
        )
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(unavailable)
    }
}

/// Срабатывание может исчезнуть при удалении расписания. После commit
/// приёма идентификатор попытки уже не удостоверяет право выдачи.
pub(super) async fn current(
    conn: &mut PgConnection,
    registry: &Registry,
    limits: &LimitsConfig,
    owner: Uuid,
    run: Uuid,
    conversation: Uuid,
    grant: Option<Uuid>,
) -> Result<bool, sqlx::Error> {
    type Anchor = (Uuid, Json<Saved>, Option<Json<auto::Pin>>);
    let row: Option<Anchor> = sqlx::query_as(
        "select s.id,s.go_native_choice,a.provenance->'auto_selection' from schedule_runs r
          join schedules s on s.id=r.schedule_id and s.owner_id=r.owner_id and s.revision=r.claimed_revision
          join conversations c on c.id=r.session_id and c.owner_id=s.owner_id
          join owners o on o.id=s.owner_id
          join go_native_reservations a on a.conversation_id=c.id and a.start_anchor and a.owner_id=o.id
           and a.operation_id=r.id and a.authority_origin='schedule' and a.authority_initiator=r.id
         where r.id=$1 and r.owner_id=$2 and r.session_id=$3 and r.state='started'
           and (s.enabled or r.manual) and s.go_intent in ('explicit','native_auto') and s.go_native_choice is not null
           and s.agent_origin=($4::uuid is not null) and a.authority_grant_id is not distinct from $4
           and c.parent_conversation_id is null and c.trashed_at is null
           and (not s.agent_origin or (s.memory_domain=c.memory_domain and s.agent_origin_harness is not null
                and s.agent_origin_mode is not null and s.agent_origin_machine_id is not null))
         for share of s,r,o nowait")
        .bind(run).bind(owner).bind(conversation).bind(grant).fetch_optional(&mut *conn).await?;
    let Some((id, Json(saved), pin)) = row else {
        return Ok(false);
    };
    let Some(schedule) = schedules::get(conn, owner, id).await? else {
        return Ok(false);
    };
    let intent = go::load_intent(conn, id).await?;
    let choice = match (&saved, pin, intent) {
        (Saved::Auto(set), Some(pin), ScheduleGoIntent::NativeAuto) => {
            let Some(choice) = set.current(conn, registry, &schedule, &pin, grant).await? else {
                return Ok(false);
            };
            choice
        }
        (Saved::Manual(choice), None, intent @ ScheduleGoIntent::Explicit(_)) => {
            let live = select(
                conn,
                Some(registry),
                owner,
                &schedule.target,
                &intent,
                grant.is_some(),
            )
            .await;
            if !matches!(live,Ok(Some(Json(value))) if value==saved) {
                return Ok(false);
            }
            choice
        }
        _ => return Ok(false),
    };
    if choice.grant != grant
        || schedules::agent::check_fire(
            conn,
            &schedule,
            choice.machine,
            &choice.harness,
            Some(&choice.mode),
        )
        .await
        .is_err()
    {
        return Ok(false);
    }
    Ok(choice
        .check_rules(conn, limits, Some(conversation))
        .await
        .is_ok())
}

pub(crate) async fn verify_proposal(
    conn: &mut PgConnection,
    owner: Uuid,
    request: Uuid,
    choice: &Option<Json<Saved>>,
) -> Result<(), ScheduleError> {
    let pinned: Option<Json<Saved>> = sqlx::query_scalar(
        "select go_native_choice from go_request_permission_pins where owner_id=$1 and request_id=$2")
        .bind(owner).bind(request).fetch_optional(conn).await?.flatten();
    if &pinned != choice {
        return Err(refused());
    }
    Ok(())
}
