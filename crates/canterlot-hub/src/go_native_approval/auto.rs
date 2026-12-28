//! Один выбор на новую беседу. Вызывающий проверяет право инициатора на
//! машину, каталог и параметры запуска. Список содержит исходные индексы
//! допустимых кандидатов одной модели. После выбора в той же транзакции
//! резервируют только победителя. Для продолжения используется сохранённый Pin.

use canterlot_proto::worker::v1::GoNativeExecutionBinding;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

use super::{
    ApprovalError, ExecutionControl, NewOperationDecision, Scope, authority,
    eligibility::{PaidProjection, check_proved_operation_in_tx},
    load_active_approval, load_generations_for_update, lock_machine_in_tx, prove_execution_in_tx,
    start::{self, NativeStartRequest},
};
use crate::{
    config::LimitsConfig,
    conversations, go_accounts, go_usage,
    quota_identity::QuotaPair,
    quota_turns,
    session::Registry,
    session_tools::{
        go_selection::{self, AccountIdentity},
        routing, whitelist,
    },
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Pin {
    pub grant: Uuid,
    pub delegation: Option<Uuid>,
    pub expected_minutes: i64,
    pub candidate_index: usize,
    pub reason: String,
    route_revisions: Option<(i64, i64)>,
}

impl Pin {
    // Полномочие выбора принадлежит создателю. Например, ввод владельца
    // после брифа делегата не превращает его выбор в решение владельца.
    pub(super) async fn valid(
        &self,
        conn: &mut PgConnection,
        owner: Uuid,
        approval: Uuid,
        initial_start: bool,
    ) -> Result<bool, sqlx::Error> {
        let Some(current) = authority::auto_grants(conn, owner, approval).await? else {
            return Ok(false);
        };
        let allowed = match self.delegation {
            Some(id) => {
                current.delegate_auto_grant_id == Some(self.grant)
                    && current.delegation_grant_id == Some(id)
            }
            None => current.owner_auto_grant_id == Some(self.grant),
        };
        if !allowed || self.grant.is_nil() {
            return Ok(false);
        }
        if initial_start && let Some((policy, list)) = self.route_revisions {
            return sqlx::query_scalar("select exists(select 1 from owners where id=$1 and routing_policy_revision=$2 and spawn_whitelist_revision=$3)")
            .bind(owner).bind(policy).bind(list).fetch_one(conn).await;
        }
        Ok(true)
    }
}

pub(crate) struct Candidate<'a> {
    pub profile: Option<&'a str>,
    pub index: usize,
    pub harness: &'a str,
    pub effort: Option<&'a str>,
    pub mode: &'a str,
}

pub(crate) struct Request<'a> {
    pub scope: Scope,
    pub delegate: bool,
    pub model: &'a str,
    pub workdir: &'a str,
    pub level: Option<&'a str>,
    pub required_effort: Option<&'a str>,
    pub expected_minutes: i64,
    pub route_revisions: Option<(i64, i64)>,
    pub candidates: &'a [Candidate<'a>],
}

pub(crate) struct Selected {
    pub control: ExecutionControl,
    pub binding: GoNativeExecutionBinding,
    pub activation_epoch: Uuid,
    pub effort: String,
    pub pin: Pin,
}

enum Rank {
    Paid(f64, f64),
    Free(u64),
}

impl Rank {
    fn better(
        &self,
        id: &AccountIdentity,
        other: &Self,
        other_id: &AccountIdentity,
    ) -> Option<bool> {
        Some(match (self, other) {
            (Self::Paid(score, margin), Self::Paid(s, m)) => {
                go_selection::paid_preferred((*score, *margin, id), (*s, *m, other_id))
            }
            (Self::Free(n), Self::Free(m)) => {
                go_selection::free_preferred((*n, id), (*m, other_id))
            }
            _ => return None,
        })
    }
}

pub(super) async fn available(
    conn: &mut PgConnection,
    owner: Uuid,
    binding: &GoNativeExecutionBinding,
    exclude: Option<Uuid>,
) -> Result<bool, sqlx::Error> {
    let (policy, _) = routing::load_policy(conn, owner).await?;
    let key = format!("{}/{}", binding.harness, binding.model);
    let Some(limit) = policy.max_parallel.get(&key) else {
        return Ok(true);
    };
    let active = go_accounts::active_parallel_turns_in_tx(
        conn,
        owner,
        &binding.harness,
        &binding.model,
        &binding.usage_source,
        exclude,
    )
    .await?;
    Ok(*limit > 0 && active < *limit as u64)
}

/// Вызывать под разрешающим флагом нативного запуска до замков очередей.
/// При отказе нельзя переходить к другому способу запуска.
pub(crate) async fn select_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    req: Request<'_>,
    limits: &LimitsConfig,
) -> Result<Result<Selected, &'static str>, ApprovalError> {
    let scope = req.scope;
    let Scope {
        owner,
        machine,
        control: connection,
        restore,
    } = scope;
    if !(routing::MIN_EXPECTED_MINUTES..=routing::MAX_EXPECTED_MINUTES)
        .contains(&req.expected_minutes)
        || !canterlot_proto::go_declarations::valid_launch_model(req.model)
        || req.candidates.is_empty()
    {
        return Ok(Err("native_route_unavailable"));
    }
    if !lock_policy(tx, owner, machine).await? {
        return Ok(Err("native_machine_unavailable"));
    }
    // Сначала все поколения в штатном порядке, затем источники по метке.
    // Первый замер не должен устареть за время ожидания второго замка.
    let rows = load_generations_for_update(tx, owner, machine).await?;
    let Some(live) = registry.native_catalog_snapshot(owner, machine, connection, restore) else {
        return Ok(Err("native_catalog_unavailable"));
    };
    let mut entries: Vec<_> = live
        .catalog
        .entries
        .iter()
        .filter(|e| {
            req.candidates.iter().any(|c| {
                c.harness == e.harness && c.profile.is_none_or(|profile| profile == e.profile_name)
            }) && e.models.iter().any(|m| m.model == req.model)
                && rows.contains_key(&(e.harness.clone(), e.profile_name.clone()))
        })
        .collect();
    entries.sort_by_key(|e| &e.usage_source);
    for entry in &entries {
        go_usage::lock_poll_pair_in_tx(tx, owner, &entry.usage_source).await?;
    }
    let Some(control) = ExecutionControl::capture(registry, scope).filter(|c| {
        c.incarnation() == live.incarnation
            && c.report_generation == live.report_generation
            && registry.go_native_start_data(c.command_scope()).is_some()
    }) else {
        return Ok(Err("native_catalog_unavailable"));
    };
    let catalogs = routing::load_catalogs(tx, machine).await?;
    let list = whitelist::view(tx, owner).await?;
    let mut best: Option<(Rank, AccountIdentity, Selected)> = None;
    let mut refusal = "native_no_matching_profile";
    let mut eligible = 0;
    for entry in entries {
        let Some(catalog) = catalogs.get(&entry.harness) else {
            continue;
        };
        if req.route_revisions.is_some()
            && !whitelist::allows(
                &list.entries,
                &entry.harness,
                req.model,
                catalog.first_model().unwrap_or_default(),
            )
        {
            continue;
        }
        let Some(model) = entry.models.iter().find(|m| m.model == req.model) else {
            continue;
        };
        let Some((candidate, effort)) = req
            .candidates
            .iter()
            .filter(|c| {
                c.harness == entry.harness
                    && c.profile
                        .is_none_or(|profile| profile == entry.profile_name)
                    && catalog.has_mode(c.mode)
            })
            .find_map(|candidate| {
                let effort = routing::resolve_named_effort(
                    req.model,
                    &model.efforts,
                    &model.default_effort,
                    candidate.effort.or(req.required_effort),
                    req.level,
                )
                .ok()?;
                req.required_effort
                    .is_none_or(|required| required == effort)
                    .then_some((candidate, effort))
            })
        else {
            continue;
        };
        let Some(approval) =
            load_active_approval(tx, owner, machine, &entry.harness, &entry.profile_name).await?
        else {
            continue;
        };
        let Some(grants) = authority::auto_grants(tx, owner, approval.request_id).await? else {
            continue;
        };
        let pair = if req.delegate {
            grants
                .delegate_auto_grant_id
                .zip(grants.delegation_grant_id)
                .map(|(grant, id)| (grant, Some(id)))
        } else {
            grants.owner_auto_grant_id.map(|grant| (grant, None))
        };
        let Some((grant, delegation)) = pair else {
            if refusal == "native_no_matching_profile" {
                refusal = "native_auto_consent_required";
            }
            continue;
        };
        let request = NativeStartRequest {
            scope,
            operation_id: Uuid::now_v7(),
            approval_request_id: approval.request_id,
            profile: &entry.profile_name,
            harness: &entry.harness,
            model: req.model,
            effort: &effort,
            permission_mode: candidate.mode,
            workdir: req.workdir,
        };
        let Some((_, binding)) = start::derive_binding(tx, registry, control, &request).await?
        else {
            continue;
        };
        if !available(tx, owner, &binding, None).await? {
            refusal = "native_parallel_busy";
            continue;
        }
        refusal = "native_quota_unavailable";
        let Some(proof) = prove_execution_in_tx(tx, registry, control, &binding, limits)
            .await?
            .filter(|p| p.control == control)
        else {
            continue;
        };
        let activation_epoch = proof.activation_epoch;
        let rank = match check_proved_operation_in_tx(
            tx,
            control,
            &binding,
            proof,
            PaidProjection::NewTurn,
            req.expected_minutes,
            Some(limits),
        )
        .await?
        {
            NewOperationDecision::Denied(_) => continue,
            NewOperationDecision::Paid { facts, .. } => {
                Rank::Paid(facts.headroom.score, facts.headroom.margin)
            }
            NewOperationDecision::Free(_) => {
                let Ok(pair) = QuotaPair::new("opencode", &binding.usage_source) else {
                    continue;
                };
                Rank::Free(
                    quota_turns::turn_workload_in_tx(tx, owner, &pair)
                        .await?
                        .free,
                )
            }
        };
        eligible += 1;
        let identity = AccountIdentity {
            harness: binding.harness.clone(),
            model: binding.model.clone(),
            account: binding.usage_source.clone(),
        };
        if let Some((other, id, _)) = &best {
            match rank.better(&identity, other, id) {
                Some(true) => (),
                Some(false) => continue,
                None => return Ok(Err("native_inconsistent_price")),
            }
        }
        let reason = match rank {
            Rank::Paid(..) => "highest_headroom",
            Rank::Free(_) => "lowest_free_workload",
        };
        let pin = Pin {
            grant,
            delegation,
            expected_minutes: req.expected_minutes,
            candidate_index: candidate.index,
            reason: reason.into(),
            route_revisions: req.route_revisions,
        };
        best = Some((
            rank,
            identity,
            Selected {
                control,
                binding,
                activation_epoch,
                effort,
                pin,
            },
        ));
    }
    let Some((_, _, mut selected)) = best else {
        return Ok(Err(refusal));
    };
    if eligible == 1 {
        selected.pin.reason = if req.route_revisions.is_none() {
            "fixed_harness"
        } else {
            "only_eligible_profile"
        }
        .into();
    }
    if ExecutionControl::capture(registry, scope) != Some(control) {
        return Ok(Err("native_catalog_changed"));
    }
    Ok(Ok(selected))
}

#[derive(Clone, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NativeAutoKind {
    NativeAuto,
}

#[derive(Clone, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct NativeAutoBody {
    pub kind: NativeAutoKind,
    pub machine_id: Uuid,
    pub model: String,
    pub effort: Option<String>,
    pub workdir: String,
    pub permission_mode: String,
    /// Указывают либо харнесс, либо тип задачи из политики владельца.
    pub harness: Option<String>,
    pub task_type: Option<String>,
    pub level: Option<String>,
}

/// Сравниваем только варианты первой применимой модели. Остальные модели
/// сохраняют свои места и не служат запасным вариантом при отказе.
pub(crate) fn route_group<'a>(
    task: &'a routing::TaskType,
    workdir: &str,
    level: Option<&str>,
    requested: Option<&str>,
) -> Result<Vec<(usize, &'a routing::Candidate)>, &'static str> {
    if task.isolated != Some(false) || task.preset.as_deref().is_some_and(|p| p != "clean") {
        return Err("native_route_unsupported");
    }
    let mut group = Vec::new();
    let mut model = requested;
    for (index, c) in task.candidates.iter().enumerate() {
        if level.is_some_and(|level| {
            c.levels
                .as_ref()
                .is_some_and(|levels| !levels.iter().any(|l| l == level))
        }) || routing::excluded_prefix(&c.exclude_workdirs, workdir).is_some()
        {
            continue;
        }
        if *model.get_or_insert(&c.model) != c.model {
            if group.is_empty() {
                return Err("native_route_model_order");
            }
            continue;
        }
        if c.go_intent.is_some()
            || c.nudge
                .as_ref()
                .is_some_and(|value| value.as_bool() != Some(false))
            || c.watchdog_minutes.is_some()
            || c.preset.as_deref().is_some_and(|p| p != "clean")
            || !matches!(c.harness.as_str(), "opencode" | "pi")
            || !canterlot_proto::go_declarations::valid_launch_model(&c.model)
        {
            return Err("native_route_unsupported");
        }
        group.push((index, c));
    }
    if group.is_empty() {
        return Err("native_route_unavailable");
    }
    Ok(group)
}

pub(crate) async fn lock_policy(
    conn: &mut PgConnection,
    owner: Uuid,
    machine: Uuid,
) -> Result<bool, sqlx::Error> {
    conversations::lock_owner(conn, owner).await?;
    if !lock_machine_in_tx(conn, owner, machine).await? {
        return Ok(false);
    }
    go_usage::legacy_drain::lock_owner_in_tx(conn, owner).await?;
    Ok(true)
}

pub(crate) async fn select_owner_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    owner: Uuid,
    restore: Uuid,
    body: &NativeAutoBody,
    limits: &LimitsConfig,
    guards: &crate::config::GuardsConfig,
) -> Result<Result<Selected, &'static str>, start::NativeStartError> {
    let machine = body.machine_id;
    conversations::lock_owner(tx, owner).await?;
    conversations::session_machine(tx, owner, machine).await?;
    if !lock_machine_in_tx(tx, owner, machine).await? {
        return Ok(Err("native_machine_unavailable"));
    }
    go_usage::legacy_drain::lock_owner_in_tx(tx, owner).await?;
    let roots =
        sqlx::query_scalar("select allowed_roots from machines where id=$1 and owner_id=$2")
            .bind(machine)
            .bind(owner)
            .fetch_one(&mut **tx)
            .await?;
    if !conversations::workdir_allowed(&body.workdir, &roots) {
        return Err(conversations::CreateError::WorkdirNotAllowed.into());
    }
    let Some(control) = registry.connection_id(machine) else {
        return Ok(Err("native_machine_unavailable"));
    };
    let scope = Scope {
        owner,
        machine,
        control,
        restore,
    };
    let (policy, revision) = routing::load_policy(tx, owner).await?;
    let mode = body.permission_mode.as_str();
    let mut candidates = Vec::new();
    let mut expected_minutes = routing::DEFAULT_EXPECTED_MINUTES;
    let mut route_revisions = None;
    if let Some(task_type) = &body.task_type {
        let Some(task) = policy.task_types.get(task_type) else {
            return Ok(Err("native_unknown_task"));
        };
        let group = match route_group(
            task,
            &body.workdir,
            body.level.as_deref(),
            Some(&body.model),
        ) {
            Ok(group) => group,
            Err(reason) => return Ok(Err(reason)),
        };
        let (_, list_revision) = whitelist::view_with_revision(tx, owner).await?;
        route_revisions = Some((revision, list_revision));
        expected_minutes = task.expected_minutes;
        for (index, c) in group {
            candidates.push(Candidate {
                profile: None,
                index,
                harness: &c.harness,
                effort: c.effort.as_deref(),
                mode,
            });
        }
    } else if let Some(harness) = body.harness.as_deref() {
        candidates.push(Candidate {
            profile: None,
            index: 0,
            harness,
            effort: body.effort.as_deref(),
            mode,
        });
    }
    let req = Request {
        scope,
        delegate: false,
        model: &body.model,
        workdir: &body.workdir,
        level: body.level.as_deref(),
        required_effort: body.effort.as_deref(),
        expected_minutes,
        route_revisions,
        candidates: &candidates,
    };
    let selected = match select_in_tx(tx, registry, req, limits).await? {
        Ok(selected) => selected,
        Err(reason) => return Ok(Err(reason)),
    };
    if crate::session_tools::guard::check_in_tx(
        tx,
        owner,
        machine,
        None,
        guards,
        chrono::Utc::now(),
    )
    .await?
    .blocked()
    {
        return Ok(Err("native_machine_busy"));
    }
    Ok(Ok(selected))
}

pub(crate) async fn reserve_owner_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    owner: Uuid,
    restore: Uuid,
    body: &NativeAutoBody,
    limits: &LimitsConfig,
    guards: &crate::config::GuardsConfig,
) -> Result<Result<(start::NativeStartTicket, Selected), &'static str>, start::NativeStartError> {
    let selected =
        match select_owner_in_tx(tx, registry, owner, restore, body, limits, guards).await? {
            Ok(selected) => selected,
            Err(reason) => return Ok(Err(reason)),
        };
    let scope = selected.control.scope();
    let mode = body.permission_mode.as_str();
    let binding = &selected.binding;
    let request = NativeStartRequest {
        scope,
        operation_id: Uuid::now_v7(),
        approval_request_id: binding
            .approval_request_id
            .parse()
            .map_err(|_| sqlx::Error::Protocol("invalid native approval".into()))?,
        profile: &binding.profile_name,
        harness: &binding.harness,
        model: &binding.model,
        effort: &selected.effort,
        permission_mode: mode,
        workdir: &body.workdir,
    };
    let Some(ticket) = start::reserve_start_in_tx(
        tx,
        registry,
        selected.control,
        &request,
        start::StartOrigin::Auto(&selected),
        limits,
    )
    .await?
    else {
        return Ok(Err("native_choice_changed"));
    };
    Ok(Ok((ticket, selected)))
}
