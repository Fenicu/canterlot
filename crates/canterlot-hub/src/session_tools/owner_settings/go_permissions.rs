//! Управляемые постоянные права аккаунта Go (`Авто` и делегаты) через
//! существующие `settings.read` и `settings.propose`. Пишет только общим
//! писателем `go_sources::save_permissions_in_tx` после решения владельца.

use std::collections::{BTreeMap, BTreeSet};

use canterlot_proto::limits::valid_account;
use chrono::{DateTime, SecondsFormat, Utc};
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
    pub(crate) incomplete: Vec<&'static str>,
}

pub(crate) fn access_fingerprint(owner: Uuid) -> String {
    settings_evidence::access_hash(json!({"owner": owner, "kind": KIND}))
}

fn observed_wire(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[derive(Clone, Copy)]
struct ConversationVisibilityRow {
    id: Uuid,
    memory_domain: Option<String>,
    side_of: Option<Uuid>,
    trashed_at: Option<DateTime<Utc>>,
}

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
    let rows: Vec<(Uuid, Option<String>, Option<Uuid>, Option<DateTime<Utc>>)> = sqlx::query_as(
        "select id,memory_domain,side_of,trashed_at
           from conversations where owner_id=$1 and id=any($2)",
    )
    .bind(owner)
    .bind(unique.iter().copied().collect::<Vec<_>>())
    .fetch_all(&mut *conn)
    .await?;
    let mut out = BTreeMap::new();
    for (id, domain, side, trashed) in rows {
        let row = ConversationVisibilityRow {
            id,
            memory_domain: domain,
            side_of: side,
            trashed_at: trashed,
        };
        let visible = row.trashed_at.is_none()
            && row.side_of.is_none()
            && (row.id == caller_conversation
                || crate::session_tools::access::same_domain(
                    role.domain.as_deref(),
                    row.memory_domain.as_deref(),
                ));
        out.insert(row.id, visible);
    }
    for id in unique {
        out.entry(id).or_insert(false);
    }
    Ok(out)
}

async fn impact_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    caller_conversation: Uuid,
    role: &RoleProjection,
    account: &str,
) -> Result<(PermissionImpact, Vec<&'static str>), sqlx::Error> {
    let mut incomplete = BTreeSet::new();
    let unissued = crate::go_policy::unissued_permission_commands_in_tx(
        &mut *conn, owner, account, true, true,
    )
    .await?;
    let bound: Vec<Uuid> = sqlx::query_scalar(
        "select distinct conversation_id from go_chat_bindings
          where owner_id=$1 and account=$2",
    )
    .bind(owner)
    .bind(account)
    .fetch_all(&mut *conn)
    .await?;
    let approvals: Vec<(Uuid, Option<Uuid>, String)> = sqlx::query_as(
        "select requested_by_conversation_id,target_conversation_id,state
           from go_explicit_approvals
          where owner_id=$1 and account=$2 and state in ('pending','granted')",
    )
    .bind(owner)
    .bind(account)
    .fetch_all(&mut *conn)
    .await?;
    let schedule_rows: Vec<(Uuid, Option<String>, Value, bool)> = sqlx::query_as(
        "select id,memory_domain,target,enabled
           from schedules where owner_id=$1 and go_account=$2",
    )
    .bind(owner)
    .bind(account)
    .fetch_all(&mut *conn)
    .await?;
    let rule_rows: Vec<String> = sqlx::query_scalar(
        "select provider_group from quota_binding_overrides
          where owner_id=$1 and target_kind='pair' and target_subscription='opencode'
            and target_account=$2",
    )
    .bind(owner)
    .bind(account)
    .fetch_all(&mut *conn)
    .await?;

    let mut conversation_ids: Vec<Uuid> = Vec::new();
    for command in &unissued {
        conversation_ids.push(command.conversation_id);
    }
    conversation_ids.extend(bound.iter().copied());
    for (requested, target, _) in &approvals {
        conversation_ids.push(*requested);
        if let Some(target) = target {
            conversation_ids.push(*target);
        }
    }
    let mut parsed_schedules = Vec::new();
    for (id, domain, target, enabled) in &schedule_rows {
        let Some(domain) = domain.as_deref() else {
            incomplete.insert("hidden_schedule");
            continue;
        };
        if role.domain.as_deref() != Some(domain) {
            incomplete.insert("hidden_schedule");
            continue;
        }
        let target =
            serde_json::from_value::<crate::schedules::ScheduleTarget>(target.clone()).ok();
        let target_chat = match target.as_ref() {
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
        parsed_schedules.push((*id, *enabled, target_chat));
    }
    let visible = visible_conversations_in_tx(
        &mut *conn,
        owner,
        caller_conversation,
        role,
        &conversation_ids,
    )
    .await?;
    if unissued.iter().any(|command| {
        !visible
            .get(&command.conversation_id)
            .copied()
            .unwrap_or(false)
    }) {
        incomplete.insert("hidden_unissued_operation");
    }
    if bound
        .iter()
        .any(|id| !visible.get(id).copied().unwrap_or(false))
    {
        incomplete.insert("hidden_chat");
    }
    if approvals.iter().any(|(requested, target, _)| {
        !visible.get(requested).copied().unwrap_or(false)
            || target.is_some_and(|id| !visible.get(&id).copied().unwrap_or(false))
    }) {
        incomplete.insert("hidden_approval");
    }
    let mut schedule_count = 0_usize;
    let mut enabled_schedules = 0_usize;
    for (_, enabled, target_chat) in parsed_schedules {
        if target_chat.is_some_and(|id| !visible.get(&id).copied().unwrap_or(false)) {
            incomplete.insert("hidden_schedule");
            continue;
        }
        schedule_count += 1;
        if enabled {
            enabled_schedules += 1;
        }
    }
    if rule_rows.iter().any(|provider_group| {
        !provider_group.is_empty() && super::go_profiles::safe_label(provider_group, 64).is_none()
    }) {
        incomplete.insert("hidden_rule");
    }
    let unissued_auto = unissued
        .iter()
        .filter(|command| command.intent.as_str() == "auto")
        .count();
    let unissued_delegate = unissued
        .iter()
        .filter(|command| command.actor.as_str() == "delegate")
        .count();
    let unissued_conversations = unissued
        .iter()
        .map(|command| command.conversation_id)
        .collect::<BTreeSet<_>>()
        .len();
    let pending_approvals = approvals
        .iter()
        .filter(|(_, _, state)| state.as_str() == "pending")
        .count();
    let granted_approvals = approvals
        .iter()
        .filter(|(_, _, state)| state.as_str() == "granted")
        .count();
    Ok((
        PermissionImpact {
            unissued_auto,
            unissued_delegate,
            unissued_total: unissued.len(),
            bound_conversations: bound.iter().collect::<BTreeSet<_>>().len(),
            unissued_conversations,
            pending_approvals,
            granted_approvals,
            schedules: schedule_count,
            enabled_schedules,
            rules: rule_rows.len(),
        },
        incomplete.into_iter().collect(),
    ))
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
    let (impact, impact_incomplete) =
        impact_in_tx(&mut *conn, owner, caller_conversation, role, account).await?;
    incomplete.extend(impact_incomplete);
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
    object.insert(
        "notice".to_owned(),
        json!(format!("{change_label}. {unissued} {approvals}")),
    );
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
    let mut basis = json!({
        "account": facts.account,
        "restore_generation": facts.restore_generation,
        "permission_revision": facts.permission_revision,
        "flags": {
            "auto_enabled": facts.auto_enabled,
            "delegates_allowed": facts.delegates_allowed,
            "auto_epoch": facts.auto_epoch,
            "delegate_epoch": facts.delegate_epoch,
        },
        "projection": projection,
        "revision": revision,
    });
    let keys = vec![role_dependency_key(conversation)];
    settings_evidence::attach_dependencies(conn, &mut basis, &keys).await?;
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
}

fn parse_uuid(value: Option<&Value>) -> Option<Uuid> {
    Uuid::parse_str(value?.as_str()?).ok()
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
    Some(PermissionPin {
        account,
        restore_generation,
        permission_revision,
        auto_enabled,
        delegates_allowed,
        auto_epoch,
        delegate_epoch,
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
        || !settings_evidence::dependencies_live_match(conn, &expected.basis).await?
    {
        return Ok(false);
    }
    Ok(true)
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

pub(super) async fn read_go_permissions(
    context: &ToolContext,
    caller: &Caller,
    args: SettingReadArgs,
    conn: &mut PgConnection,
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
