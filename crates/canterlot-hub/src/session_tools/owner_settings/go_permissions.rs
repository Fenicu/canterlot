//! Управляемые постоянные права аккаунта Go (`Авто` и делегаты) через
//! существующие `settings.read` и `settings.propose`. Пишет только общим
//! писателем `go_sources::save_permissions_in_tx` после решения владельца.

use std::collections::{BTreeMap, BTreeSet};

use canterlot_proto::limits::valid_account;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::*;
use crate::go_sources::{self, GoPairLifecycleMode, GoSourcesError};

pub(crate) const SETTING_ID: &str = "go_permissions";
pub(crate) const KIND: &str = "go_permissions";
pub(crate) const TITLE: &str = "Права аккаунта Go";

const DESCRIPTION: &str = "Сохранённые права Авто и делегатов одного управляемого аккаунта Go без запуска и платной готовности";
const NOTICE: &str = "Только сохранённые права управляемой пары Go. Изменение не связывает нативный профиль, не выдаёт платную готовность и не останавливает уже выданную или идущую работу.";
const MAX_BLOCKER_CODES: usize = 32;
const MAX_SCOPE_IDENTITIES: usize = 64;
const SCOPE_FETCH_LIMIT: i64 = MAX_SCOPE_IDENTITIES as i64 + 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GoPermissionsSelector {
    pub(crate) account: String,
}

pub(crate) fn parse_selector(raw: Option<&str>) -> Result<GoPermissionsSelector, ToolError> {
    let Some(raw) = raw else {
        return Err(invalid(
            "go_permissions needs go_account with one authorized account label",
        ));
    };
    if !valid_account(raw) {
        return Err(invalid(
            "go_permissions go_account must be one authorized account label",
        ));
    }
    Ok(GoPermissionsSelector {
        account: raw.to_owned(),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PermissionToggle {
    AutoEnabled,
    DelegatesAllowed,
}

impl PermissionToggle {
    pub(crate) fn field(self) -> &'static str {
        match self {
            Self::AutoEnabled => "auto_enabled",
            Self::DelegatesAllowed => "delegates_allowed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PermissionPatch {
    pub(crate) toggle: PermissionToggle,
    pub(crate) value: bool,
}

pub(crate) fn parse_after(after: &Value) -> Result<PermissionPatch, ToolError> {
    let Some(object) = after.as_object() else {
        return Err(invalid(
            "go_permissions: after must contain exactly one boolean field auto_enabled or delegates_allowed",
        ));
    };
    if object.len() != 1 {
        return Err(invalid(
            "go_permissions: after must contain exactly one boolean field auto_enabled or delegates_allowed",
        ));
    }
    let Some((field, value)) = object.iter().next() else {
        return Err(invalid(
            "go_permissions: after must contain exactly one boolean field auto_enabled or delegates_allowed",
        ));
    };
    let toggle = match field.as_str() {
        "auto_enabled" => PermissionToggle::AutoEnabled,
        "delegates_allowed" => PermissionToggle::DelegatesAllowed,
        _ => {
            return Err(invalid(
                "go_permissions: after must contain exactly one boolean field auto_enabled or delegates_allowed",
            ));
        }
    };
    let Some(value) = value.as_bool() else {
        return Err(invalid(format!(
            "go_permissions: after.{} must be a boolean",
            toggle.field()
        )));
    };
    Ok(PermissionPatch { toggle, value })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PermissionImpact {
    pub(crate) unissued_auto: usize,
    pub(crate) unissued_delegate: usize,
    pub(crate) unissued_total: usize,
    pub(crate) bound_conversations: usize,
    pub(crate) unissued_conversations: usize,
    pub(crate) pending_approvals: usize,
    pub(crate) granted_approvals: usize,
    pub(crate) schedules: usize,
    pub(crate) enabled_schedules: usize,
    pub(crate) rules: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UnissuedScopeIdentity {
    pub(crate) command_id: Uuid,
    pub(crate) conversation_id: Uuid,
    pub(crate) kind: String,
    pub(crate) delivery_state: String,
    pub(crate) claimed: bool,
    pub(crate) intent: String,
    pub(crate) actor: String,
    pub(crate) approval_id: Option<Uuid>,
    pub(crate) auto_epoch: i64,
    pub(crate) delegate_epoch: i64,
    pub(crate) machine_id: Uuid,
    pub(crate) harness: String,
    pub(crate) profile_id: Uuid,
    pub(crate) binding_revision: Uuid,
    pub(crate) account_revision: i64,
    pub(crate) catalog_generation: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BindingScopeIdentity {
    pub(crate) conversation_id: Uuid,
    pub(crate) machine_id: Uuid,
    pub(crate) harness: String,
    pub(crate) profile_id: Uuid,
    pub(crate) current_binding_revision: Uuid,
    pub(crate) last_account_revision: i64,
    pub(crate) last_catalog_generation: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ApprovalScopeIdentity {
    pub(crate) approval_id: Uuid,
    pub(crate) operation_key: String,
    pub(crate) requested_by_conversation_id: Uuid,
    pub(crate) target_conversation_id: Option<Uuid>,
    pub(crate) machine_id: Uuid,
    pub(crate) harness: String,
    pub(crate) profile_id: Uuid,
    pub(crate) binding_revision: Uuid,
    pub(crate) account_revision: i64,
    pub(crate) catalog_generation: i64,
    pub(crate) model: String,
    pub(crate) pricing: String,
    pub(crate) state: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ScheduleScopeIdentity {
    pub(crate) id: Uuid,
    pub(crate) enabled: bool,
    pub(crate) memory_domain: String,
    pub(crate) target: Value,
    pub(crate) go_intent: Option<String>,
    pub(crate) go_account: Option<String>,
    pub(crate) visible_revision: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RuleScopeIdentity {
    pub(crate) machine_id: Uuid,
    pub(crate) harness: String,
    pub(crate) group_kind: String,
    pub(crate) provider_group: String,
    pub(crate) revision: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PermissionScope {
    pub(crate) unissued: Vec<UnissuedScopeIdentity>,
    pub(crate) bindings: Vec<BindingScopeIdentity>,
    pub(crate) approvals: Vec<ApprovalScopeIdentity>,
    pub(crate) schedules: Vec<ScheduleScopeIdentity>,
    pub(crate) rules: Vec<RuleScopeIdentity>,
}

impl PermissionScope {
    fn total(&self) -> usize {
        self.unissued.len()
            + self.bindings.len()
            + self.approvals.len()
            + self.schedules.len()
            + self.rules.len()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LifecycleScopeIdentity {
    pub(crate) mode: Option<String>,
    pub(crate) origin: Option<String>,
    pub(crate) polling_machine_id: Option<Uuid>,
    pub(crate) converted_at: Option<String>,
    pub(crate) confirmation_id: Option<Uuid>,
    pub(crate) activation_epoch: Option<Uuid>,
    pub(crate) activation_attempt_floor: Option<i64>,
    pub(crate) activation_established_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SourceScopeIdentity {
    pub(crate) machine_id: Uuid,
    pub(crate) profile_id: Uuid,
    pub(crate) binding_revision: Uuid,
    pub(crate) source_state: String,
    pub(crate) account_revision: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ConsumerScopeIdentity {
    pub(crate) machine_id: Uuid,
    pub(crate) harness: String,
    pub(crate) profile_id: Uuid,
    pub(crate) binding_revision: Uuid,
    pub(crate) account_revision: i64,
    pub(crate) catalog_state: String,
    pub(crate) catalog_generation: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LegacyScopeIdentity {
    pub(crate) machine_id: Uuid,
    pub(crate) harness: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PermissionIdentity {
    pub(crate) account: String,
    pub(crate) lifecycle: LifecycleScopeIdentity,
    pub(crate) sources: Vec<SourceScopeIdentity>,
    pub(crate) consumers: Vec<ConsumerScopeIdentity>,
    pub(crate) legacy_scopes: Vec<LegacyScopeIdentity>,
}

#[derive(Clone, Debug)]
pub(crate) struct PermissionFacts {
    pub(crate) account: String,
    pub(crate) restore_generation: Uuid,
    pub(crate) auto_enabled: bool,
    pub(crate) delegates_allowed: bool,
    pub(crate) permission_revision: i64,
    pub(crate) auto_epoch: i64,
    pub(crate) delegate_epoch: i64,
    pub(crate) lifecycle_mode: &'static str,
    pub(crate) lifecycle_origin: Option<&'static str>,
    pub(crate) blockers: Vec<String>,
    pub(crate) impact: PermissionImpact,
    pub(crate) scope: PermissionScope,
    pub(crate) identity: PermissionIdentity,
    pub(crate) incomplete: Vec<&'static str>,
}

pub(crate) fn access_fingerprint(owner: Uuid) -> String {
    settings_evidence::access_hash(json!({"owner": owner, "kind": KIND}))
}

fn observed_wire(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Millis, true)
}

type ConversationVisibilityRow = (Uuid, Option<String>, Option<Uuid>, Option<DateTime<Utc>>);

async fn visible_conversations_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    caller_conversation: Uuid,
    role: &RoleProjection,
    ids: &[Uuid],
) -> Result<BTreeMap<Uuid, bool>, sqlx::Error> {
    let mut unique = BTreeSet::new();
    for id in ids {
        unique.insert(*id);
    }
    let rows: Vec<ConversationVisibilityRow> = sqlx::query_as(
        "select id,memory_domain,side_of,trashed_at
           from conversations where owner_id=$1 and id=any($2)",
    )
    .bind(owner)
    .bind(unique.iter().copied().collect::<Vec<_>>())
    .fetch_all(&mut *conn)
    .await?;
    let mut out = BTreeMap::new();
    for (id, domain, side, trashed) in rows {
        let visible = trashed.is_none()
            && side.is_none()
            && (id == caller_conversation
                || crate::session_tools::access::same_domain(
                    role.domain.as_deref(),
                    domain.as_deref(),
                ));
        out.insert(id, visible);
    }
    for id in unique {
        out.entry(id).or_insert(false);
    }
    Ok(out)
}

type BindingScopeRow = (Uuid, Uuid, String, Uuid, Uuid, i64, i64);
type ApprovalScopeRow = (
    Uuid,
    String,
    Uuid,
    Option<Uuid>,
    Uuid,
    String,
    Uuid,
    Uuid,
    i64,
    i64,
    String,
    String,
    String,
);
type ScheduleScopeRow = (
    Uuid,
    Option<String>,
    Value,
    bool,
    Option<String>,
    Option<String>,
    i64,
);
type RuleScopeRow = (Uuid, String, String, String, i64);

fn sort_scope(scope: &mut PermissionScope) {
    scope.unissued.sort_by(|left, right| {
        left.conversation_id
            .cmp(&right.conversation_id)
            .then_with(|| left.kind.cmp(&right.kind))
            .then_with(|| left.command_id.cmp(&right.command_id))
    });
    scope.bindings.sort_by_key(|item| item.conversation_id);
    scope.approvals.sort_by_key(|item| item.approval_id);
    scope.schedules.sort_by_key(|item| item.id);
    scope.rules.sort_by(|left, right| {
        left.machine_id
            .cmp(&right.machine_id)
            .then_with(|| left.harness.cmp(&right.harness))
            .then_with(|| left.group_kind.cmp(&right.group_kind))
            .then_with(|| left.provider_group.cmp(&right.provider_group))
    });
}

async fn impact_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    caller_conversation: Uuid,
    role: &RoleProjection,
    account: &str,
) -> Result<(PermissionImpact, PermissionScope, Vec<&'static str>), sqlx::Error> {
    let mut incomplete = BTreeSet::new();
    let unissued = crate::go_policy::unissued_permission_commands_in_tx(
        &mut *conn,
        owner,
        account,
        true,
        true,
        Some(SCOPE_FETCH_LIMIT),
    )
    .await?;
    if unissued.len() > MAX_SCOPE_IDENTITIES {
        incomplete.insert("response_budget");
    }
    let bound: Vec<BindingScopeRow> = sqlx::query_as(
        "select conversation_id,machine_id,harness,profile_id,current_binding_revision,
                last_account_revision,last_catalog_generation
           from go_chat_bindings
          where owner_id=$1 and account=$2
          order by conversation_id
          limit $3",
    )
    .bind(owner)
    .bind(account)
    .bind(SCOPE_FETCH_LIMIT)
    .fetch_all(&mut *conn)
    .await?;
    if bound.len() > MAX_SCOPE_IDENTITIES {
        incomplete.insert("response_budget");
    }
    let approvals: Vec<ApprovalScopeRow> = sqlx::query_as(
        "select approval_id,operation_key,requested_by_conversation_id,target_conversation_id,
                machine_id,harness,profile_id,binding_revision,account_revision,
                catalog_generation,model,pricing,state
           from go_explicit_approvals
          where owner_id=$1 and account=$2 and state in ('pending','granted')
          order by approval_id
          limit $3",
    )
    .bind(owner)
    .bind(account)
    .bind(SCOPE_FETCH_LIMIT)
    .fetch_all(&mut *conn)
    .await?;
    if approvals.len() > MAX_SCOPE_IDENTITIES {
        incomplete.insert("response_budget");
    }
    let schedule_rows: Vec<ScheduleScopeRow> = sqlx::query_as(
        "select id,memory_domain,target,enabled,go_intent,go_account,visible_revision
           from schedules
          where owner_id=$1 and go_account=$2
          order by id
          limit $3",
    )
    .bind(owner)
    .bind(account)
    .bind(SCOPE_FETCH_LIMIT)
    .fetch_all(&mut *conn)
    .await?;
    if schedule_rows.len() > MAX_SCOPE_IDENTITIES {
        incomplete.insert("response_budget");
    }
    let rule_rows: Vec<RuleScopeRow> = sqlx::query_as(
        "select machine_id,harness,group_kind,provider_group,revision
           from quota_binding_overrides
          where owner_id=$1 and target_kind='pair' and target_subscription='opencode'
            and target_account=$2
          order by machine_id,harness,group_kind,provider_group
          limit $3",
    )
    .bind(owner)
    .bind(account)
    .bind(SCOPE_FETCH_LIMIT)
    .fetch_all(&mut *conn)
    .await?;
    if rule_rows.len() > MAX_SCOPE_IDENTITIES {
        incomplete.insert("response_budget");
    }

    let mut conversation_ids: Vec<Uuid> = Vec::new();
    for command in &unissued {
        conversation_ids.push(command.conversation_id);
    }
    for (conversation_id, ..) in &bound {
        conversation_ids.push(*conversation_id);
    }
    for (_, _, requested, target, ..) in &approvals {
        conversation_ids.push(*requested);
        if let Some(target) = target {
            conversation_ids.push(*target);
        }
    }
    let mut parsed_schedules: Vec<(ScheduleScopeIdentity, Option<Uuid>)> = Vec::new();
    for (id, domain, target_value, enabled, go_intent, go_account, visible_revision) in
        schedule_rows
    {
        let Some(domain) = domain else {
            incomplete.insert("hidden_schedule");
            continue;
        };
        if role.domain.as_deref() != Some(domain.as_str()) {
            incomplete.insert("hidden_schedule");
            continue;
        }
        let parsed =
            serde_json::from_value::<crate::schedules::ScheduleTarget>(target_value.clone()).ok();
        let target_chat = match parsed.as_ref() {
            Some(crate::schedules::ScheduleTarget::ExistingSession { conversation_id })
            | Some(crate::schedules::ScheduleTarget::SessionReport { conversation_id }) => {
                conversation_ids.push(*conversation_id);
                Some(*conversation_id)
            }
            Some(crate::schedules::ScheduleTarget::NewSession { .. }) => None,
            None => {
                incomplete.insert("hidden_schedule");
                continue;
            }
        };
        parsed_schedules.push((
            ScheduleScopeIdentity {
                id,
                enabled,
                memory_domain: domain,
                target: target_value,
                go_intent,
                go_account,
                visible_revision,
            },
            target_chat,
        ));
    }
    let visible = visible_conversations_in_tx(
        &mut *conn,
        owner,
        caller_conversation,
        role,
        &conversation_ids,
    )
    .await?;

    let mut scope = PermissionScope::default();
    for command in unissued {
        if !visible
            .get(&command.conversation_id)
            .copied()
            .unwrap_or(false)
        {
            incomplete.insert("hidden_unissued_operation");
            continue;
        }
        scope.unissued.push(UnissuedScopeIdentity {
            command_id: command.command_id,
            conversation_id: command.conversation_id,
            kind: command.kind,
            delivery_state: command.delivery_state,
            claimed: command.claimed,
            intent: command.intent,
            actor: command.actor,
            approval_id: command.approval_id,
            auto_epoch: command.auto_epoch,
            delegate_epoch: command.delegate_epoch,
            machine_id: command.machine_id,
            harness: command.harness,
            profile_id: command.profile_id,
            binding_revision: command.binding_revision,
            account_revision: command.account_revision,
            catalog_generation: command.catalog_generation,
        });
    }
    for (
        conversation_id,
        machine_id,
        harness,
        profile_id,
        current_binding_revision,
        last_account_revision,
        last_catalog_generation,
    ) in bound
    {
        if !visible.get(&conversation_id).copied().unwrap_or(false) {
            incomplete.insert("hidden_chat");
            continue;
        }
        scope.bindings.push(BindingScopeIdentity {
            conversation_id,
            machine_id,
            harness,
            profile_id,
            current_binding_revision,
            last_account_revision,
            last_catalog_generation,
        });
    }
    for (
        approval_id,
        operation_key,
        requested_by_conversation_id,
        target_conversation_id,
        machine_id,
        harness,
        profile_id,
        binding_revision,
        account_revision,
        catalog_generation,
        model,
        pricing,
        state,
    ) in approvals
    {
        if !visible
            .get(&requested_by_conversation_id)
            .copied()
            .unwrap_or(false)
            || target_conversation_id
                .is_some_and(|target| !visible.get(&target).copied().unwrap_or(false))
        {
            incomplete.insert("hidden_approval");
            continue;
        }
        scope.approvals.push(ApprovalScopeIdentity {
            approval_id,
            operation_key,
            requested_by_conversation_id,
            target_conversation_id,
            machine_id,
            harness,
            profile_id,
            binding_revision,
            account_revision,
            catalog_generation,
            model,
            pricing,
            state,
        });
    }
    for (identity, target_chat) in parsed_schedules {
        if target_chat.is_some_and(|chat| !visible.get(&chat).copied().unwrap_or(false)) {
            incomplete.insert("hidden_schedule");
            continue;
        }
        scope.schedules.push(identity);
    }
    for (machine_id, harness, group_kind, provider_group, revision) in rule_rows {
        if !provider_group.is_empty()
            && super::go_profiles::safe_label(&provider_group, 64).is_none()
        {
            incomplete.insert("hidden_rule");
            continue;
        }
        scope.rules.push(RuleScopeIdentity {
            machine_id,
            harness,
            group_kind,
            provider_group,
            revision,
        });
    }
    sort_scope(&mut scope);
    if scope.total() > MAX_SCOPE_IDENTITIES {
        incomplete.insert("response_budget");
    }

    let unissued_auto = scope
        .unissued
        .iter()
        .filter(|command| command.intent.as_str() == "auto")
        .count();
    let unissued_delegate = scope
        .unissued
        .iter()
        .filter(|command| command.actor.as_str() == "delegate")
        .count();
    let unissued_conversations = scope
        .unissued
        .iter()
        .map(|command| command.conversation_id)
        .collect::<BTreeSet<_>>()
        .len();
    let pending_approvals = scope
        .approvals
        .iter()
        .filter(|approval| approval.state.as_str() == "pending")
        .count();
    let granted_approvals = scope
        .approvals
        .iter()
        .filter(|approval| approval.state.as_str() == "granted")
        .count();
    Ok((
        PermissionImpact {
            unissued_auto,
            unissued_delegate,
            unissued_total: scope.unissued.len(),
            bound_conversations: scope.bindings.len(),
            unissued_conversations,
            pending_approvals,
            granted_approvals,
            schedules: scope.schedules.len(),
            enabled_schedules: scope
                .schedules
                .iter()
                .filter(|schedule| schedule.enabled)
                .count(),
            rules: scope.rules.len(),
        },
        scope,
        incomplete.into_iter().collect(),
    ))
}

async fn identity_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    account: &str,
    view: &go_sources::GoAccountView,
) -> Result<PermissionIdentity, sqlx::Error> {
    type LifecycleRow = (
        String,
        String,
        Option<Uuid>,
        Option<DateTime<Utc>>,
        Option<Uuid>,
        Option<Uuid>,
        Option<i64>,
        Option<DateTime<Utc>>,
    );
    let lifecycle_row: Option<LifecycleRow> = sqlx::query_as(
        "select mode,origin,polling_machine_id,converted_at,confirmation_id,activation_epoch,
                activation_attempt_floor,activation_established_at
           from quota_pair_lifecycle
          where owner_id=$1 and provider='opencode' and account=$2",
    )
    .bind(owner)
    .bind(account)
    .fetch_optional(&mut *conn)
    .await?;
    let lifecycle = match lifecycle_row {
        Some((
            mode,
            origin,
            polling_machine_id,
            converted_at,
            confirmation_id,
            activation_epoch,
            activation_attempt_floor,
            activation_established_at,
        )) => LifecycleScopeIdentity {
            mode: Some(mode),
            origin: Some(origin),
            polling_machine_id,
            converted_at: converted_at.map(|at| at.to_rfc3339_opts(SecondsFormat::Micros, true)),
            confirmation_id,
            activation_epoch,
            activation_attempt_floor,
            activation_established_at: activation_established_at
                .map(|at| at.to_rfc3339_opts(SecondsFormat::Micros, true)),
        },
        None => LifecycleScopeIdentity {
            mode: None,
            origin: None,
            polling_machine_id: None,
            converted_at: None,
            confirmation_id: None,
            activation_epoch: None,
            activation_attempt_floor: None,
            activation_established_at: None,
        },
    };
    let mut sources: Vec<SourceScopeIdentity> = view
        .sources
        .iter()
        .map(|source| SourceScopeIdentity {
            machine_id: source.machine_id,
            profile_id: source.profile_id,
            binding_revision: source.binding_revision,
            source_state: source.source_state.clone(),
            account_revision: source.account_revision,
        })
        .collect();
    sources.sort_by(|left, right| {
        left.machine_id
            .cmp(&right.machine_id)
            .then_with(|| left.profile_id.cmp(&right.profile_id))
    });
    let mut consumers: Vec<ConsumerScopeIdentity> = view
        .consumers
        .iter()
        .map(|consumer| ConsumerScopeIdentity {
            machine_id: consumer.machine_id,
            harness: consumer.harness.clone(),
            profile_id: consumer.profile_id,
            binding_revision: consumer.binding_revision,
            account_revision: consumer.account_revision,
            catalog_state: consumer.catalog_state.clone(),
            catalog_generation: consumer.catalog_generation,
        })
        .collect();
    consumers.sort_by(|left, right| {
        left.machine_id
            .cmp(&right.machine_id)
            .then_with(|| left.harness.cmp(&right.harness))
            .then_with(|| left.profile_id.cmp(&right.profile_id))
    });
    let mut legacy_scopes: Vec<LegacyScopeIdentity> = view
        .legacy_scopes
        .iter()
        .map(|scope| LegacyScopeIdentity {
            machine_id: scope.machine_id,
            harness: scope.harness.clone(),
        })
        .collect();
    legacy_scopes.sort_by(|left, right| {
        left.machine_id
            .cmp(&right.machine_id)
            .then_with(|| left.harness.cmp(&right.harness))
    });
    Ok(PermissionIdentity {
        account: account.to_owned(),
        lifecycle,
        sources,
        consumers,
        legacy_scopes,
    })
}

fn scope_dependency_key(owner: Uuid, account: &str) -> String {
    format!("value:go_permissions_scope:{owner}:{account}")
}

fn approval_dependency_key(approval_id: Uuid) -> String {
    format!("value:go_permissions_approval:{approval_id}")
}

fn binding_dependency_key(conversation_id: Uuid) -> String {
    format!("value:go_permissions_binding:{conversation_id}")
}

fn command_dependency_key(command_id: Uuid) -> String {
    format!("value:go_permissions_command:{command_id}")
}

fn rule_dependency_key(
    owner: Uuid,
    machine_id: Uuid,
    harness: &str,
    group_kind: &str,
    provider_group: &str,
) -> String {
    format!("value:limit_rule:{owner}:{machine_id}:{harness}:{group_kind}:{provider_group}")
}

fn dependency_keys(owner: Uuid, facts: &PermissionFacts) -> Vec<String> {
    let mut keys = BTreeSet::new();
    keys.insert(scope_dependency_key(owner, &facts.account));
    keys.insert(format!("value:go_legacy_rules:{}:{}", owner, facts.account));
    for approval in &facts.scope.approvals {
        keys.insert(role_dependency_key(approval.requested_by_conversation_id));
        if let Some(target) = approval.target_conversation_id {
            keys.insert(role_dependency_key(target));
        }
        keys.insert(approval_dependency_key(approval.approval_id));
    }
    for binding in &facts.scope.bindings {
        keys.insert(role_dependency_key(binding.conversation_id));
        keys.insert(binding_dependency_key(binding.conversation_id));
    }
    for command in &facts.scope.unissued {
        keys.insert(role_dependency_key(command.conversation_id));
        keys.insert(command_dependency_key(command.command_id));
    }
    for schedule in &facts.scope.schedules {
        keys.insert(format!("value:schedule:{}", schedule.id));
        if let Ok(target) =
            serde_json::from_value::<crate::schedules::ScheduleTarget>(schedule.target.clone())
        {
            match target {
                crate::schedules::ScheduleTarget::ExistingSession { conversation_id }
                | crate::schedules::ScheduleTarget::SessionReport { conversation_id } => {
                    keys.insert(role_dependency_key(conversation_id));
                }
                crate::schedules::ScheduleTarget::NewSession { .. } => {}
            }
        }
    }
    for rule in &facts.scope.rules {
        keys.insert(rule_dependency_key(
            owner,
            rule.machine_id,
            &rule.harness,
            &rule.group_kind,
            &rule.provider_group,
        ));
    }
    keys.into_iter().collect()
}

pub(crate) fn dependency_keys_for_facts(
    owner: Uuid,
    conversation: Uuid,
    facts: &PermissionFacts,
) -> Vec<String> {
    let mut keys = dependency_keys(owner, facts);
    keys.push(role_dependency_key(conversation));
    keys.sort();
    keys.dedup();
    keys
}

pub(crate) fn scope_hash(facts: &PermissionFacts) -> String {
    settings_evidence::hash_json(&json!(facts.scope))
}

pub(crate) fn identity_hash(facts: &PermissionFacts) -> String {
    settings_evidence::hash_json(&json!(facts.identity))
}

pub(crate) async fn facts_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    caller_conversation: Uuid,
    role: &RoleProjection,
    account: &str,
    limits: &LimitsConfig,
) -> Result<Option<PermissionFacts>, GoSourcesError> {
    let now = observed_at(conn).await.map_err(GoSourcesError::Db)?;
    let Some(view) = go_sources::account_in_tx(&mut *conn, owner, account, now, limits).await?
    else {
        return Ok(None);
    };
    let restore = match restore_generation(conn).await {
        Ok(restore) => restore,
        Err(sqlx::Error::RowNotFound) => return Err(GoSourcesError::Invalid("restore_generation")),
        Err(error) => return Err(error.into()),
    };
    let (auto_epoch, delegate_epoch) =
        crate::go_policy::load_permission_epochs_in_tx(&mut *conn, owner, account).await?;
    let mut blockers: BTreeSet<String> = view
        .blockers
        .iter()
        .map(|blocker| super::go_conversion::safe_code(&blocker.code))
        .collect();
    let mut incomplete = BTreeSet::new();
    if blockers.len() > MAX_BLOCKER_CODES {
        blockers = blockers.into_iter().take(MAX_BLOCKER_CODES).collect();
        incomplete.insert("blockers_truncated");
    }
    let (impact, scope, impact_incomplete) =
        impact_in_tx(&mut *conn, owner, caller_conversation, role, account).await?;
    incomplete.extend(impact_incomplete);
    let identity = identity_in_tx(&mut *conn, owner, account, &view).await?;
    if identity.sources.len() + identity.consumers.len() + identity.legacy_scopes.len()
        > MAX_SCOPE_IDENTITIES
    {
        incomplete.insert("response_budget");
    }
    let lifecycle_mode = match view.lifecycle.mode {
        GoPairLifecycleMode::Legacy => "legacy",
        GoPairLifecycleMode::Named => "named",
    };
    let lifecycle_origin = match view.lifecycle.origin.as_deref() {
        Some("fresh") => Some("fresh"),
        Some("converted") => Some("converted"),
        _ => None,
    };
    Ok(Some(PermissionFacts {
        account: account.to_owned(),
        restore_generation: restore,
        auto_enabled: view.permissions.auto_enabled,
        delegates_allowed: view.permissions.delegates_allowed,
        permission_revision: view.permissions.revision,
        auto_epoch,
        delegate_epoch,
        lifecycle_mode,
        lifecycle_origin,
        blockers: blockers.into_iter().collect(),
        impact,
        scope,
        identity,
        incomplete: incomplete.into_iter().collect(),
    }))
}

fn effective_json(auto_enabled: bool, delegates_allowed: bool) -> Value {
    let owner_auto = if auto_enabled { "enabled" } else { "disabled" };
    let delegates_explicit = if delegates_allowed {
        "allowed"
    } else {
        "requires_explicit_approval"
    };
    let delegate_auto = match (auto_enabled, delegates_allowed) {
        (true, true) => "enabled",
        (false, false) => "disabled_auto_and_delegates",
        (false, true) => "disabled_auto",
        (true, false) => "disabled_delegates",
    };
    json!({
        "owner_explicit": "not_governed_by_managed_permissions",
        "owner_auto": owner_auto,
        "delegates_explicit": delegates_explicit,
        "delegate_auto": delegate_auto,
        "delegate_auto_requires_both": true,
        "native_profile_rights": "separate",
        "paid_readiness": "not_established",
    })
}

fn affected_json(facts: &PermissionFacts) -> Value {
    if !facts.incomplete.is_empty() {
        return json!({
            "complete": false,
            "reason": "hidden_or_incomplete_scope",
            "incomplete": facts.incomplete,
            "claimed_or_running": "not_stopped",
        });
    }
    json!({
        "complete": true,
        "unissued_operations": {
            "auto": facts.impact.unissued_auto,
            "delegate": facts.impact.unissued_delegate,
            "total": facts.impact.unissued_total,
        },
        "conversations": {
            "bound": facts.impact.bound_conversations,
            "with_unissued_operations": facts.impact.unissued_conversations,
        },
        "explicit_approvals": {
            "pending": facts.impact.pending_approvals,
            "granted": facts.impact.granted_approvals,
        },
        "schedules": {
            "total": facts.impact.schedules,
            "enabled": facts.impact.enabled_schedules,
        },
        "rules": {"total": facts.impact.rules},
        "claimed_or_running": "not_stopped",
    })
}

pub(crate) fn projection_for(facts: &PermissionFacts) -> Value {
    let notice = format!(
        "Сохранённые права управляемой пары {}: {} и {}. {}",
        facts.account,
        if facts.auto_enabled {
            "Авто включено"
        } else {
            "Авто выключено"
        },
        if facts.delegates_allowed {
            "доступ делегатов разрешён"
        } else {
            "доступ делегатов запрещён"
        },
        NOTICE
    );
    json!({
        "account": facts.account,
        "auto_enabled": facts.auto_enabled,
        "delegates_allowed": facts.delegates_allowed,
        "revision": facts.permission_revision,
        "lifecycle": {
            "mode": facts.lifecycle_mode,
            "origin": facts.lifecycle_origin,
        },
        "effective": effective_json(facts.auto_enabled, facts.delegates_allowed),
        "blockers": facts.blockers,
        "unknowns": ["paid_readiness_not_established"],
        "affected": affected_json(facts),
        "incomplete": facts.incomplete,
        "paid_readiness": "not_established",
        "notice": notice,
    })
}

fn change_effect(facts: &PermissionFacts, patch: PermissionPatch) -> Value {
    let account = &facts.account;
    let change_label = match (patch.toggle, patch.value) {
        (PermissionToggle::AutoEnabled, true) => {
            format!("Авто управляемой пары {account} включается")
        }
        (PermissionToggle::AutoEnabled, false) => {
            format!("Авто управляемой пары {account} выключается")
        }
        (PermissionToggle::DelegatesAllowed, true) => {
            format!("Доступ делегатов к управляемой паре {account} включается")
        }
        (PermissionToggle::DelegatesAllowed, false) => {
            format!("Доступ делегатов к управляемой паре {account} выключается")
        }
    };
    let (operation_label, operation_count) = match patch.toggle {
        PermissionToggle::AutoEnabled => ("Авто", facts.impact.unissued_auto),
        PermissionToggle::DelegatesAllowed => ("делегатов", facts.impact.unissued_delegate),
    };
    let revoking = !patch.value;
    let unissued = if revoking {
        if operation_count > 0 {
            format!("Будут отменены неисполненные операции ({operation_label}): {operation_count}.")
        } else {
            format!("Неисполненных операций ({operation_label}) для отмены нет.")
        }
    } else {
        "Существующие неисполненные операции не отменяются.".to_owned()
    };
    let explicit_approvals = if patch.toggle == PermissionToggle::DelegatesAllowed && !patch.value {
        let total = facts.impact.pending_approvals + facts.impact.granted_approvals;
        if total > 0 {
            format!("Будут отозваны разовые одобрения: {total}.")
        } else {
            "Ожидающих и выданных разовых одобрений нет.".to_owned()
        }
    } else {
        "Разовые одобрения не меняются.".to_owned()
    };
    let summary = format!(
        "{change_label}. {unissued} Уже захваченная или выполняющаяся работа не останавливается."
    );
    json!({
        "account": account,
        "change": change_label,
        "summary": summary,
        "unissued_operations": unissued,
        "conversations": format!(
            "Чаты, привязки и очереди не удаляются; чатов с неисполненными операциями: {}.",
            facts.impact.unissued_conversations
        ),
        "explicit_approvals": explicit_approvals,
        "schedules": format!(
            "Расписания и правила не переписываются; будущие проверки прав учтут изменение (расписаний: {}, правил: {}).",
            facts.impact.schedules, facts.impact.rules
        ),
        "native_profile_rights": "Права нативного профиля не меняются.",
        "paid_readiness": "Платная готовность не устанавливается.",
    })
}

pub(crate) fn after_projection(
    before: &Value,
    facts: &PermissionFacts,
    patch: PermissionPatch,
) -> Option<Value> {
    if !facts.incomplete.is_empty() || before != &projection_for(facts) {
        return None;
    }
    let no_op = match patch.toggle {
        PermissionToggle::AutoEnabled => facts.auto_enabled == patch.value,
        PermissionToggle::DelegatesAllowed => facts.delegates_allowed == patch.value,
    };
    if no_op {
        return None;
    }
    let (auto_enabled, delegates_allowed) = match patch.toggle {
        PermissionToggle::AutoEnabled => (patch.value, facts.delegates_allowed),
        PermissionToggle::DelegatesAllowed => (facts.auto_enabled, patch.value),
    };
    let effect = change_effect(facts, patch);
    let change_label = effect["change"].as_str().unwrap_or("Изменение прав");
    let unissued = effect["unissued_operations"]
        .as_str()
        .unwrap_or("Существующие неисполненные операции не отменяются.");
    let approvals = effect["explicit_approvals"]
        .as_str()
        .unwrap_or("Разовые одобрения не меняются.");
    let notice = format!("{change_label}. {unissued} {approvals}");
    let mut after = before.clone();
    let object = after.as_object_mut()?;
    object.insert("auto_enabled".to_owned(), json!(auto_enabled));
    object.insert("delegates_allowed".to_owned(), json!(delegates_allowed));
    object.insert("revision".to_owned(), json!(facts.permission_revision + 1));
    object.insert(
        "effective".to_owned(),
        effective_json(auto_enabled, delegates_allowed),
    );
    object.insert("effect".to_owned(), effect);
    object.insert("notice".to_owned(), json!(notice));
    Some(after)
}

pub(crate) fn patch_from_change(change: &SettingChange) -> Option<PermissionPatch> {
    let before_auto = change.before.get("auto_enabled")?.as_bool()?;
    let before_delegates = change.before.get("delegates_allowed")?.as_bool()?;
    let after_auto = change.after.get("auto_enabled")?.as_bool()?;
    let after_delegates = change.after.get("delegates_allowed")?.as_bool()?;
    match (
        before_auto != after_auto,
        before_delegates != after_delegates,
    ) {
        (true, false) => Some(PermissionPatch {
            toggle: PermissionToggle::AutoEnabled,
            value: after_auto,
        }),
        (false, true) => Some(PermissionPatch {
            toggle: PermissionToggle::DelegatesAllowed,
            value: after_delegates,
        }),
        _ => None,
    }
}

pub(crate) fn change_matches(
    change: &SettingChange,
    expected: &EvidenceBinding,
    facts: &PermissionFacts,
) -> bool {
    if change.snippet_id.is_some()
        || change.schedule_id.is_some()
        || change.base_revision != expected.visible_revision
        || change.before != expected.basis["projection"]
    {
        return false;
    }
    let Some(patch) = patch_from_change(change) else {
        return false;
    };
    after_projection(&change.before, facts, patch).is_some_and(|after| change.after == after)
}

pub(crate) async fn evidence_for_complete_facts(
    conn: &mut PgConnection,
    facts: &PermissionFacts,
    owner: Uuid,
    conversation: Uuid,
) -> Result<Option<EvidenceBinding>, sqlx::Error> {
    if !facts.incomplete.is_empty() {
        return Ok(None);
    }
    let projection = projection_for(facts);
    let revision = js_safe_revision(&projection);
    let scope_hash = scope_hash(facts);
    let identity_hash = identity_hash(facts);
    let keys = dependency_keys_for_facts(owner, conversation, facts);
    let dependencies = settings_evidence::dependency_snapshot(conn, &keys).await?;
    let dependencies_hash = settings_evidence::hash_json(&dependencies);
    let basis = json!({
        "account": facts.account,
        "restore_generation": facts.restore_generation,
        "permission_revision": facts.permission_revision,
        "flags": {
            "auto_enabled": facts.auto_enabled,
            "delegates_allowed": facts.delegates_allowed,
            "auto_epoch": facts.auto_epoch,
            "delegate_epoch": facts.delegate_epoch,
        },
        "scope_hash": scope_hash,
        "identity_hash": identity_hash,
        "dependencies_hash": dependencies_hash,
        "projection": projection,
        "revision": revision,
    });
    Ok(Some(EvidenceBinding {
        kind: KIND.to_owned(),
        resource_id: None,
        projection_hash: settings_evidence::projection_hash(&projection, revision),
        visible_revision: revision,
        basis,
        access_fingerprint: access_fingerprint(owner),
    }))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PermissionPin {
    pub(crate) account: String,
    pub(crate) restore_generation: Uuid,
    pub(crate) permission_revision: i64,
    pub(crate) auto_enabled: bool,
    pub(crate) delegates_allowed: bool,
    pub(crate) auto_epoch: i64,
    pub(crate) delegate_epoch: i64,
    pub(crate) scope_hash: String,
    pub(crate) identity_hash: String,
    pub(crate) dependencies_hash: String,
}

fn parse_uuid(value: Option<&Value>) -> Option<Uuid> {
    Uuid::parse_str(value?.as_str()?).ok()
}

fn parse_digest(value: Option<&Value>) -> Option<String> {
    let value = value?.as_str()?;
    if value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Some(value.to_owned())
    } else {
        None
    }
}

pub(crate) fn pin_from_basis(basis: &Value) -> Option<PermissionPin> {
    let object = basis.as_object()?;
    let account = object.get("account")?.as_str()?.to_owned();
    if !valid_account(&account) {
        return None;
    }
    let restore_generation = parse_uuid(object.get("restore_generation"))?;
    if restore_generation.is_nil() {
        return None;
    }
    let permission_revision = object.get("permission_revision")?.as_i64()?;
    if permission_revision < 0 {
        return None;
    }
    let flags = object.get("flags")?.as_object()?;
    let auto_enabled = flags.get("auto_enabled")?.as_bool()?;
    let delegates_allowed = flags.get("delegates_allowed")?.as_bool()?;
    let auto_epoch = flags.get("auto_epoch")?.as_i64()?;
    let delegate_epoch = flags.get("delegate_epoch")?.as_i64()?;
    if auto_epoch < 0 || delegate_epoch < 0 {
        return None;
    }
    let scope_hash = parse_digest(object.get("scope_hash"))?;
    let identity_hash = parse_digest(object.get("identity_hash"))?;
    let dependencies_hash = parse_digest(object.get("dependencies_hash"))?;
    Some(PermissionPin {
        account,
        restore_generation,
        permission_revision,
        auto_enabled,
        delegates_allowed,
        auto_epoch,
        delegate_epoch,
        scope_hash,
        identity_hash,
        dependencies_hash,
    })
}

pub(crate) async fn revalidate(
    conn: &mut PgConnection,
    caller: &Caller,
    role: &RoleProjection,
    expected: &EvidenceBinding,
    limits: &LimitsConfig,
) -> Result<bool, sqlx::Error> {
    if expected.kind != KIND
        || expected.resource_id.is_some()
        || !role.can_propose
        || expected.access_fingerprint != access_fingerprint(caller.owner_id)
    {
        return Ok(false);
    }
    let Some(pin) = pin_from_basis(&expected.basis) else {
        return Ok(false);
    };
    let restore = match super::go_native_pair::current_restore_generation(conn).await? {
        Some(restore) => restore,
        None => return Ok(false),
    };
    if restore != pin.restore_generation {
        return Ok(false);
    }
    let facts = match facts_in_tx(
        conn,
        caller.owner_id,
        caller.conversation_id,
        role,
        &pin.account,
        limits,
    )
    .await
    {
        Ok(Some(facts)) => facts,
        Ok(None) => return Ok(false),
        Err(GoSourcesError::Db(error)) => return Err(error),
        Err(_) => return Ok(false),
    };
    if !facts.incomplete.is_empty()
        || facts.permission_revision != pin.permission_revision
        || facts.auto_enabled != pin.auto_enabled
        || facts.delegates_allowed != pin.delegates_allowed
        || facts.auto_epoch != pin.auto_epoch
        || facts.delegate_epoch != pin.delegate_epoch
        || facts.restore_generation != pin.restore_generation
    {
        return Ok(false);
    }
    let projection = projection_for(&facts);
    let revision = js_safe_revision(&projection);
    if revision != expected.visible_revision
        || settings_evidence::projection_hash(&projection, revision) != expected.projection_hash
        || expected.basis["projection"] != projection
        || scope_hash(&facts) != pin.scope_hash
        || identity_hash(&facts) != pin.identity_hash
    {
        return Ok(false);
    }
    let keys = dependency_keys_for_facts(caller.owner_id, caller.conversation_id, &facts);
    let snapshot = settings_evidence::dependency_snapshot(conn, &keys).await?;
    Ok(settings_evidence::hash_json(&snapshot) == pin.dependencies_hash)
}

fn answer_for(
    role: &RoleProjection,
    projection: Value,
    revision: i64,
    observed: &str,
    complete: bool,
    notice: &str,
) -> Value {
    json!({
        "setting": SETTING_ID,
        "title": TITLE,
        "description": DESCRIPTION,
        "family": "limits",
        "family_title": "Лимиты",
        "scope": "owner",
        "effect": "owner_decision",
        "actions": if complete { role.actions() } else { json!(["read"]) },
        "form_version": 1,
        "revision": revision,
        "source": "live",
        "observed_at": observed,
        "saved": projection.clone(),
        "effective": projection.clone(),
        "provenance": {
            "source": "live",
            "saved": true,
            "defaulted": false,
            "scope": "owner",
            "observed_at": observed,
            "basis": "go_permissions_live",
            "default_name": null,
            "effective_basis": "owner_visible_go_permissions",
        },
        "value": projection,
        "value_complete": complete,
        "selected": null,
        "next_cursor": null,
        "read_proof": null,
        "notice": notice,
    })
}

pub(crate) fn capability_missing() -> ToolError {
    ToolError::with_message(
        ToolErrorCode::CapabilityMissing,
        "go_permissions is unavailable without trusted live context",
    )
}

pub(crate) async fn lock_writer_locks(
    conn: &mut PgConnection,
    owner: Uuid,
    account: &str,
) -> Result<(), sqlx::Error> {
    crate::conversations::lock_owner(&mut *conn, owner).await?;
    crate::go_usage::lock_poll_pair_in_tx(&mut *conn, owner, account).await?;
    Ok(())
}

pub(crate) async fn set_writer_flag(
    conn: &mut PgConnection,
    active: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query_scalar::<_, String>("select set_config('canterlot.go_permissions_writer',$1,true)")
        .bind(if active { "1" } else { "0" })
        .fetch_one(&mut *conn)
        .await?;
    Ok(())
}

pub(crate) fn scope_after_write_matches(
    pinned: &PermissionScope,
    current: &PermissionScope,
    revoke_auto: bool,
    revoke_delegates: bool,
) -> bool {
    if pinned.bindings != current.bindings
        || pinned.schedules != current.schedules
        || pinned.rules != current.rules
    {
        return false;
    }
    if revoke_delegates {
        if !current.approvals.is_empty() {
            return false;
        }
    } else if pinned.approvals != current.approvals {
        return false;
    }
    if !revoke_auto && !revoke_delegates {
        return pinned.unissued == current.unissued;
    }
    for item in &current.unissued {
        if !pinned.unissued.contains(item) {
            return false;
        }
    }
    for item in &pinned.unissued {
        if current.unissued.contains(item) {
            continue;
        }
        let allowed = (revoke_auto && item.intent == "auto")
            || (revoke_delegates && item.actor == "delegate");
        if !allowed {
            return false;
        }
    }
    true
}

pub(super) async fn read_go_permissions(
    context: &ToolContext,
    caller: &Caller,
    args: SettingReadArgs,
    conn: &mut PgConnection,
    go_live: Option<GoLiveReadContext>,
) -> Result<Value, ToolError> {
    if args.snippet_id.is_some() {
        return Err(invalid("snippet_id is only for the snippet setting"));
    }
    if args.schedule_id.is_some() {
        return Err(invalid("schedule_id is only for the schedule setting"));
    }
    if args.go_pair.is_some() {
        return Err(invalid("go_pair is only for the go_native_pair setting"));
    }
    if args.go_action.is_some() {
        return Err(invalid("go_action is only for the go_native_pair setting"));
    }
    if args.go_conversion.is_some() {
        return Err(invalid(
            "go_conversion is only for the go_conversion setting",
        ));
    }
    if args.go_registration.is_some() {
        return Err(invalid(
            "go_registration is only for the go_registration setting",
        ));
    }
    if args.go_legacy_conversion.is_some() {
        return Err(invalid(
            "go_legacy_conversion is only for the go_legacy_conversion setting",
        ));
    }
    if args.limit.is_some() || args.cursor.is_some() {
        return Err(invalid("limit and cursor are not used by go_permissions"));
    }
    let selector = parse_selector(args.go_account.as_deref())?;
    let role = current_role(conn, caller).await?;
    if !role.can_propose {
        return Err(ToolError::with_message(
            ToolErrorCode::ReadOnlySession,
            "go_permissions is available only to a live root session with owner settings proposal authority",
        ));
    }
    let Some(live) = go_live else {
        return Err(capability_missing());
    };
    let restore = match restore_generation(conn).await {
        Ok(restore) => restore,
        Err(sqlx::Error::RowNotFound) => return Err(capability_missing()),
        Err(error) => return Err(error.into()),
    };
    if live.restore_generation != restore {
        return Err(capability_missing());
    }
    let facts = match facts_in_tx(
        conn,
        caller.owner_id,
        caller.conversation_id,
        &role,
        &selector.account,
        context.limits.as_ref(),
    )
    .await
    {
        Ok(Some(facts)) => facts,
        Ok(None) => return Err(not_found()),
        Err(GoSourcesError::Db(error)) => return Err(error.into()),
        Err(_) => {
            return Err(ToolError::with_message(
                ToolErrorCode::Internal,
                "go_permissions_unavailable",
            ));
        }
    };
    let complete = facts.incomplete.is_empty();
    let projection = projection_for(&facts);
    let revision = js_safe_revision(&projection);
    let observed = observed_wire(observed_at(conn).await?);
    let mut answer = answer_for(&role, projection, revision, &observed, complete, NOTICE);
    if !complete {
        settings_evidence::mark_read_incomplete(conn, caller, KIND, None).await?;
        return Ok(answer);
    }
    if wire_len(&answer)? + 128 > MAX_SETTINGS_PAGE_BYTES {
        settings_evidence::mark_read_incomplete(conn, caller, KIND, None).await?;
        answer["value_complete"] = json!(false);
        answer["actions"] = json!(["read"]);
        return Ok(answer);
    }
    let Some(binding) =
        evidence_for_complete_facts(conn, &facts, caller.owner_id, caller.conversation_id).await?
    else {
        settings_evidence::mark_read_incomplete(conn, caller, KIND, None).await?;
        answer["value_complete"] = json!(false);
        answer["actions"] = json!(["read"]);
        return Ok(answer);
    };
    let role_fingerprint = role.rights_fingerprint(caller.owner_id, caller.conversation_id);
    let proof =
        settings_evidence::issue_read_proof(conn, caller, &role_fingerprint, &binding).await?;
    answer["read_proof"] = json!(proof);
    Ok(answer)
}
