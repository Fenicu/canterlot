//! Явный перевод прежнего входа Go в именованную пару через карточку настроек.
//! Использует тот же расчёт предпросмотра и подтверждения, что прямой HTTP,
//! но закрепляет точные приватные факты только на хабе.

use std::collections::{BTreeMap, BTreeSet};

use canterlot_proto::limits::valid_account;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::go_conversion::{SavedLifecycleFacts, SavedLifecycleMode};
use super::*;
use crate::go_sources::{
    self, GoAccountStatus, GoConversionAffectedView, GoConversionConfirmBody,
    GoConversionExpectedView, GoConversionKind, GoConversionPreviewBody, GoConversionPreviewView,
    GoSourcesError,
};
use crate::quota_lifecycle::{self, GO_SUBSCRIPTION, LegacyFreeScope};

pub(crate) const SETTING_ID: &str = "go_legacy_conversion";
pub(crate) const KIND: &str = "go_legacy_conversion";
pub(crate) const TITLE: &str = "Перевод прежнего входа Go";

const DESCRIPTION: &str = "Явный перевод прежнего входа Go в именованную пару по существующему прямому замеру, только после подтверждения владельца";
const NOTICE: &str = "Только явный перевод прежнего входа Go: без восстановления, прекращения старого опроса, запуска замеров, нативных прав, Авто, делегатов и платной готовности. Включённые расписания, нацеленные на пару, приостанавливаются.";
const NOT_PERFORMED: [&str; 7] = [
    "recovery",
    "legacy_poller_shutdown",
    "measurement_start",
    "native_pair_grant",
    "auto_or_delegate_grant",
    "subscription_continuity_confirmation",
    "paid_readiness",
];
type FreeBlockRow = (String, String, DateTime<Utc>, DateTime<Utc>);
type ConversationVisibilityRow = (Uuid, Option<String>, Option<Uuid>, Option<DateTime<Utc>>);
type MachineNameRow = (Uuid, String);
type ScheduleVisibilityRow = (Uuid, Option<String>, Value);
type ScopeTuple = (Uuid, String);
type LegacyChatTuple = (Uuid, String, Uuid, String, String);
type LifecycleRow = (String, String, Option<Uuid>, Option<Uuid>);
type PreviewOutcome = Option<(GoConversionPreviewView, SavedLifecycleState, ImpactFacts)>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SavedOrigin {
    Fresh,
    Converted,
    Other,
}

impl SavedOrigin {
    fn as_str(self) -> Option<&'static str> {
        match self {
            Self::Fresh => Some("fresh"),
            Self::Converted => Some("converted"),
            Self::Other => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SavedLifecycleState {
    facts: SavedLifecycleFacts,
    origin: SavedOrigin,
}

impl SavedLifecycleState {
    fn named(self) -> bool {
        self.facts.mode == SavedLifecycleMode::Named
    }

    fn converted(self) -> bool {
        self.named() && self.origin == SavedOrigin::Converted
    }
}

const PENDING_CODES: [&str; 5] = [
    "poll_in_flight",
    "turn_in_flight",
    "command_in_flight",
    "input_in_flight",
    "schedule_in_flight",
];

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GoLegacyConversionSelectorArgs {
    pub(crate) kind: String,
    pub(crate) account: String,
    pub(crate) polling_machine_id: Uuid,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GoLegacyConversionSelector {
    pub(crate) account: String,
    pub(crate) polling_machine_id: Uuid,
}

pub(crate) fn parse_selector(
    args: &GoLegacyConversionSelectorArgs,
) -> Result<GoLegacyConversionSelector, ToolError> {
    if args.kind != "conversion" {
        return Err(invalid("go_legacy_conversion.kind must be conversion"));
    }
    if !valid_account(&args.account) || args.polling_machine_id.is_nil() {
        return Err(invalid(
            "go_legacy_conversion needs a valid account and polling_machine_id",
        ));
    }
    Ok(GoLegacyConversionSelector {
        account: args.account.clone(),
        polling_machine_id: args.polling_machine_id,
    })
}

pub(crate) fn capability_missing() -> ToolError {
    ToolError::with_message(
        ToolErrorCode::CapabilityMissing,
        "go_legacy_conversion is unavailable",
    )
}

pub(crate) fn access_fingerprint(owner: Uuid) -> String {
    settings_evidence::access_hash(json!({"owner": owner, "kind": KIND}))
}

fn observed_wire(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn preview_ready(view: &GoConversionPreviewView) -> bool {
    view.status == GoAccountStatus::Ready && view.blockers.is_empty()
}

pub(crate) fn ready(view: &GoConversionPreviewView, impact: &ImpactFacts) -> bool {
    preview_ready(view) && impact.incomplete.is_empty()
}

pub(crate) fn not_ready(view: &GoConversionPreviewView) -> ToolError {
    let codes = go_registration::blocker_codes(view);
    if codes.is_empty() {
        invalid("go_legacy_conversion_not_ready")
    } else {
        invalid(format!(
            "go_legacy_conversion_not_ready: {}",
            codes.join(",")
        ))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FreeBlockSnapshot {
    pub(crate) machine_id: Uuid,
    pub(crate) harness: String,
    pub(crate) provider: String,
    pub(crate) model: String,
    pub(crate) resets_at: DateTime<Utc>,
    pub(crate) observed_at: DateTime<Utc>,
}

pub(crate) struct ImpactFacts {
    pub(crate) free_blocks: Vec<FreeBlockSnapshot>,
    pub(crate) machine_names: BTreeMap<Uuid, Option<String>>,
    pub(crate) incomplete: Vec<&'static str>,
    pub(crate) visible_chats: usize,
    pub(crate) visible_rules: usize,
    pub(crate) visible_schedules: usize,
    pub(crate) visible_enabled_schedules: usize,
}

async fn free_blocks_in_tx(
    conn: &mut PgConnection,
    scopes: &[crate::go_sources::GoLegacyScopeView],
    now: DateTime<Utc>,
) -> Result<Vec<FreeBlockSnapshot>, sqlx::Error> {
    let unique: BTreeSet<(Uuid, String)> = scopes
        .iter()
        .map(|scope| (scope.machine_id, scope.harness.clone()))
        .collect();
    let mut out = Vec::new();
    for (machine_id, harness) in unique {
        let rows: Vec<FreeBlockRow> = sqlx::query_as(
            "select provider,model,resets_at,observed_at
               from free_tier_exhaustions
              where machine_id=$1 and harness=$2 and account='' and provider=$3
                and resets_at>$4
              order by provider,model",
        )
        .bind(machine_id)
        .bind(&harness)
        .bind(GO_SUBSCRIPTION)
        .bind(now)
        .fetch_all(&mut *conn)
        .await?;
        for (provider, model, resets_at, observed_at) in rows {
            out.push(FreeBlockSnapshot {
                machine_id,
                harness: harness.clone(),
                provider,
                model,
                resets_at,
                observed_at,
            });
        }
    }
    out.sort_by(|left, right| {
        (
            left.machine_id,
            left.harness.as_str(),
            left.provider.as_str(),
            left.model.as_str(),
        )
            .cmp(&(
                right.machine_id,
                right.harness.as_str(),
                right.provider.as_str(),
                right.model.as_str(),
            ))
    });
    Ok(out)
}

async fn visible_conversations_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    caller_conversation: Uuid,
    role: &RoleProjection,
    ids: &[Uuid],
) -> Result<BTreeMap<Uuid, bool>, sqlx::Error> {
    let rows: Vec<ConversationVisibilityRow> = sqlx::query_as(
        "select id,memory_domain,side_of,trashed_at
           from conversations where owner_id=$1 and id=any($2)",
    )
    .bind(owner)
    .bind(ids)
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
    for id in ids {
        out.entry(*id).or_insert(false);
    }
    Ok(out)
}

async fn impact_facts_in_tx(
    conn: &mut PgConnection,
    caller: &Caller,
    role: &RoleProjection,
    view: &GoConversionPreviewView,
    now: DateTime<Utc>,
) -> Result<ImpactFacts, sqlx::Error> {
    let free_blocks = free_blocks_in_tx(&mut *conn, &view.legacy_scopes, now).await?;
    let mut machine_ids: BTreeSet<Uuid> = BTreeSet::new();
    machine_ids.insert(view.polling_machine_id);
    for scope in &view.legacy_scopes {
        machine_ids.insert(scope.machine_id);
    }
    for chat in &view.affected.chats {
        machine_ids.insert(chat.machine_id);
    }
    for rule in &view.affected.rules {
        machine_ids.insert(rule.machine_id);
    }
    let machine_rows: Vec<MachineNameRow> =
        sqlx::query_as("select id,name from machines where owner_id=$1 and id=any($2)")
            .bind(caller.owner_id)
            .bind(machine_ids.iter().copied().collect::<Vec<_>>())
            .fetch_all(&mut *conn)
            .await?;
    let machine_names: BTreeMap<Uuid, Option<String>> = machine_ids
        .into_iter()
        .map(|id| {
            let name = machine_rows
                .iter()
                .find(|(machine, _)| *machine == id)
                .and_then(|(_, name)| super::go_profiles::safe_name(name));
            (id, name)
        })
        .collect();

    let mut incomplete: BTreeSet<&'static str> = BTreeSet::new();
    let chat_ids: Vec<Uuid> = view
        .affected
        .chats
        .iter()
        .map(|chat| chat.conversation_id)
        .collect();
    let chat_visible = visible_conversations_in_tx(
        &mut *conn,
        caller.owner_id,
        caller.conversation_id,
        role,
        &chat_ids,
    )
    .await?;
    let visible_chats = chat_ids
        .iter()
        .filter(|id| chat_visible.get(id).copied().unwrap_or(false))
        .count();
    if chat_visible.values().any(|visible| !visible) {
        incomplete.insert("hidden_chat");
    }
    let schedule_ids: Vec<Uuid> = view
        .affected
        .schedules
        .iter()
        .map(|schedule| schedule.schedule_id)
        .collect();
    let schedule_rows: Vec<ScheduleVisibilityRow> = sqlx::query_as(
        "select id,memory_domain,target from schedules
          where owner_id=$1 and id=any($2)",
    )
    .bind(caller.owner_id)
    .bind(&schedule_ids)
    .fetch_all(&mut *conn)
    .await?;
    let mut target_chats = Vec::new();
    let mut parsed_schedules = Vec::new();
    for id in &schedule_ids {
        let Some((_, domain, target)) = schedule_rows.iter().find(|(row, _, _)| row == id) else {
            incomplete.insert("hidden_schedule");
            continue;
        };
        let domain_visible = role
            .domain
            .as_deref()
            .is_some_and(|expected| domain.as_deref() == Some(expected));
        let target =
            serde_json::from_value::<crate::schedules::ScheduleTarget>(target.clone()).ok();
        let target_chat = match target.as_ref() {
            Some(crate::schedules::ScheduleTarget::ExistingSession { conversation_id })
            | Some(crate::schedules::ScheduleTarget::SessionReport { conversation_id }) => {
                target_chats.push(*conversation_id);
                Some(*conversation_id)
            }
            Some(crate::schedules::ScheduleTarget::NewSession { .. }) => None,
            None => {
                incomplete.insert("hidden_schedule");
                continue;
            }
        };
        parsed_schedules.push((*id, domain_visible, target_chat));
    }
    let target_visible = visible_conversations_in_tx(
        &mut *conn,
        caller.owner_id,
        caller.conversation_id,
        role,
        &target_chats,
    )
    .await?;
    let mut visible_schedule_ids = BTreeSet::new();
    for (id, domain_visible, target_chat) in parsed_schedules {
        let target_visible =
            target_chat.is_none_or(|chat| target_visible.get(&chat).copied().unwrap_or(false));
        if domain_visible && target_visible {
            visible_schedule_ids.insert(id);
        } else {
            incomplete.insert("hidden_schedule");
        }
    }
    let visible_schedules = visible_schedule_ids.len();
    let visible_enabled_schedules = view
        .affected
        .schedules
        .iter()
        .filter(|schedule| schedule.enabled && visible_schedule_ids.contains(&schedule.schedule_id))
        .count();
    let mut visible_rules = 0;
    for rule in &view.affected.rules {
        if super::go_profiles::safe_label(&rule.provider_group, 64).is_some() {
            visible_rules += 1;
        } else {
            incomplete.insert("hidden_rule");
        }
    }
    Ok(ImpactFacts {
        free_blocks,
        machine_names,
        incomplete: incomplete.into_iter().collect(),
        visible_chats,
        visible_rules,
        visible_schedules,
        visible_enabled_schedules,
    })
}

fn pending_facts(view: &GoConversionPreviewView) -> (&'static str, Vec<String>) {
    let codes = go_registration::blocker_codes(view);
    let work_blockers: Vec<String> = codes
        .iter()
        .filter(|code| PENDING_CODES.contains(&code.as_str()))
        .cloned()
        .collect();
    let pending = if !work_blockers.is_empty() {
        "present"
    } else if view.status == GoAccountStatus::Ready && view.blockers.is_empty() {
        "not_detected"
    } else {
        "unknown"
    };
    (pending, work_blockers)
}

fn unchanged_json() -> Value {
    json!({
        "conversations": true,
        "routes": true,
        "queued_work": true,
        "permission_reset": false,
        "authorizations": {
            "owner_auto": "unchanged",
            "delegate_access": "unchanged",
            "delegate_auto": "unchanged",
            "native_approval": "unchanged",
            "native_execution": "unchanged"
        }
    })
}

fn safe_machine_name(
    impact: &ImpactFacts,
    view: &GoConversionPreviewView,
    machine_id: Uuid,
) -> Option<String> {
    impact
        .machine_names
        .get(&machine_id)
        .cloned()
        .flatten()
        .or_else(|| {
            (machine_id == view.polling_machine_id)
                .then(|| {
                    super::go_profiles::safe_name(
                        view.polling_machine_name.as_deref().unwrap_or(""),
                    )
                })
                .flatten()
        })
}

fn free_blocks_public(view: &GoConversionPreviewView, impact: &ImpactFacts) -> (usize, Vec<Value>) {
    let mut counts: BTreeMap<(Uuid, String), usize> = BTreeMap::new();
    for block in &impact.free_blocks {
        *counts
            .entry((block.machine_id, block.harness.clone()))
            .or_default() += 1;
    }
    let by_scope = counts
        .into_iter()
        .map(|((machine_id, harness), count)| {
            json!({
                "machine_id": machine_id,
                "machine_name": safe_machine_name(impact, view, machine_id),
                "harness": go_conversion::safe_code(&harness),
                "count": count,
            })
        })
        .collect();
    (impact.free_blocks.len(), by_scope)
}

fn safe_scope(
    scope: &crate::go_sources::GoLegacyScopeView,
    impact: &ImpactFacts,
    view: &GoConversionPreviewView,
) -> Value {
    json!({
        "machine_id": scope.machine_id,
        "machine_name": safe_machine_name(impact, view, scope.machine_id),
        "harness": go_conversion::safe_code(&scope.harness),
    })
}

fn projection_for(
    view: &GoConversionPreviewView,
    selector: &GoLegacyConversionSelector,
    saved: SavedLifecycleState,
    impact: &ImpactFacts,
) -> Value {
    let named = saved.named();
    let converted = saved.converted();
    let ready = preview_ready(view) && impact.incomplete.is_empty();
    let (pending_work, work_blockers) = pending_facts(view);
    let blockers = go_registration::blocker_codes(view);
    let (free_total, free_by_scope) = free_blocks_public(view, impact);
    let suspended: Vec<Value> = view
        .affected
        .schedules
        .iter()
        .filter(|schedule| schedule.enabled)
        .map(|schedule| json!(schedule.schedule_id))
        .collect();
    let legacy_scopes: Vec<Value> = view
        .legacy_scopes
        .iter()
        .map(|scope| safe_scope(scope, impact, view))
        .collect();
    let chats: Vec<Value> = view
        .affected
        .chats
        .iter()
        .map(|chat| {
            json!({
                "conversation_id": chat.conversation_id,
                "machine_id": chat.machine_id,
                "machine_name": safe_machine_name(impact, view, chat.machine_id),
                "harness": go_conversion::safe_code(&chat.harness),
            })
        })
        .collect();
    let rules: Vec<Value> = view
        .affected
        .rules
        .iter()
        .map(|rule| {
            json!({
                "machine_id": rule.machine_id,
                "machine_name": safe_machine_name(impact, view, rule.machine_id),
                "harness": go_conversion::safe_code(&rule.harness),
                "group_kind": go_conversion::safe_code(&rule.group_kind),
                "provider_group": super::go_profiles::safe_label(&rule.provider_group, 64)
                    .unwrap_or_else(|| "other".to_owned()),
                "target_kind": go_conversion::safe_code(&rule.target_kind),
                "target_subscription": rule.target_subscription.as_deref()
                    .and_then(|value| super::go_profiles::safe_label(value, 40)),
                "target_account": rule.target_account.as_deref()
                    .and_then(|value| super::go_profiles::safe_label(value, 40)),
            })
        })
        .collect();
    let schedules: Vec<Value> = view
        .affected
        .schedules
        .iter()
        .map(|schedule| {
            json!({
                "schedule_id": schedule.schedule_id,
                "enabled": schedule.enabled,
                "will_suspend": schedule.enabled,
            })
        })
        .collect();
    let machine_name = safe_machine_name(impact, view, selector.polling_machine_id);
    let (effect_conversion, effect_transition, effect_alarms) = effect_claims(converted, named);
    let (proposed_effect, proposed_transition, proposed_alarms) = if named {
        ("already_named", "unknown", "unknown")
    } else {
        ("convert_legacy_pair", "published", "may_evaluate")
    };
    json!({
        "action": "convert",
        "kind": "conversion",
        "account": selector.account,
        "machine_id": selector.polling_machine_id,
        "machine_name": machine_name.clone(),
        "converted": converted,
        "lifecycle": saved.facts.mode.as_str(),
        "saved_polling_machine_id": saved.facts.polling_machine_id,
        "proposed_lifecycle": "named",
        "proposed_polling_machine_id": selector.polling_machine_id,
        "proposed_origin": "converted",
        "status": go_conversion::status_name(view.status),
        "blocked": !ready,
        "blockers": blockers,
        "pending_work": pending_work,
        "work_blockers": work_blockers,
        "legacy_scopes": legacy_scopes,
        "affected": {
            "chats": chats,
            "rules": rules,
            "schedules": schedules,
            "complete": true
        },
        "carry_over": {
            "free_blocks": {
                "total": free_total,
                "by_scope": free_by_scope,
            }
        },
        "effect": {
            "conversion": effect_conversion,
            "transition_reading": effect_transition,
            "limit_alarms": effect_alarms,
            "free_blocks_carry_over": free_total,
            "schedules_suspended": suspended,
            "paid_readiness": "not_established"
        },
        "proposed": {
            "applied": converted,
            "requires_owner_confirmation": true,
            "confirmation_via_mcp": false,
            "lifecycle": "named",
            "polling_machine_id": selector.polling_machine_id,
            "machine_name": machine_name.clone(),
            "origin": "converted",
            "effect": proposed_effect,
            "transition_reading": proposed_transition,
            "limit_alarms": proposed_alarms,
            "free_blocks_carry_over": free_total,
            "schedules_suspended": suspended,
            "schedule_events": "schedule_changed_for_suspended",
            "paid_readiness": "not_established"
        },
        "unchanged": unchanged_json(),
        "not_performed": NOT_PERFORMED,
        "next_steps": if named {
            json!(["read_again"])
        } else if ready {
            json!(["owner_confirm_conversion", "fresh_named_measurement_before_paid_use"])
        } else {
            json!(["resolve_blockers", "read_again"])
        },
        "incomplete": [],
        "paid_readiness": "not_established"
    })
}

fn projection_incomplete(
    view: &GoConversionPreviewView,
    selector: &GoLegacyConversionSelector,
    saved: SavedLifecycleState,
    impact: &ImpactFacts,
    reasons: &[&'static str],
) -> Value {
    let named = saved.named();
    let converted = saved.converted();
    let (pending_work, work_blockers) = pending_facts(view);
    let blockers = go_registration::blocker_codes(view);
    let machine_name = safe_machine_name(impact, view, selector.polling_machine_id);
    let (effect_conversion, effect_transition, effect_alarms) = effect_claims(converted, named);
    let proposed_effect = if named {
        "already_named"
    } else {
        "scope_incomplete"
    };
    let proposed_transition = if named { "unknown" } else { "not_published" };
    let proposed_alarms = if named { "unknown" } else { "not_evaluated" };
    json!({
        "action": "convert",
        "kind": "conversion",
        "account": selector.account,
        "machine_id": selector.polling_machine_id,
        "machine_name": machine_name.clone(),
        "converted": converted,
        "lifecycle": saved.facts.mode.as_str(),
        "saved_polling_machine_id": saved.facts.polling_machine_id,
        "proposed_lifecycle": "named",
        "proposed_polling_machine_id": selector.polling_machine_id,
        "proposed_origin": "converted",
        "status": go_conversion::status_name(view.status),
        "blocked": true,
        "blockers": blockers,
        "pending_work": pending_work,
        "work_blockers": work_blockers,
        "affected": {
            "complete": false,
            "chats_count": impact.visible_chats,
            "rules_count": impact.visible_rules,
            "schedules_count": impact.visible_schedules,
            "enabled_schedules_count": impact.visible_enabled_schedules,
        },
        "carry_over": {
            "free_blocks": {
                "total": impact.free_blocks.len(),
            }
        },
        "effect": {
            "conversion": effect_conversion,
            "transition_reading": effect_transition,
            "limit_alarms": effect_alarms,
            "free_blocks_carry_over": impact.free_blocks.len(),
            "paid_readiness": "not_established"
        },
        "proposed": {
            "applied": converted,
            "requires_owner_confirmation": false,
            "confirmation_via_mcp": false,
            "lifecycle": "named",
            "polling_machine_id": selector.polling_machine_id,
            "machine_name": machine_name.clone(),
            "origin": "converted",
            "effect": proposed_effect,
            "transition_reading": proposed_transition,
            "limit_alarms": proposed_alarms,
            "paid_readiness": "not_established"
        },
        "unchanged": unchanged_json(),
        "not_performed": NOT_PERFORMED,
        "next_steps": ["read_again"],
        "incomplete": reasons,
        "paid_readiness": "not_established"
    })
}

pub(crate) fn conversion_after(before: &Value) -> Value {
    let mut after = before.clone();
    if let Some(object) = after.as_object_mut() {
        let target_machine = object.get("machine_id").cloned();
        object.insert("converted".to_owned(), json!(true));
        object.insert("lifecycle".to_owned(), json!("named"));
        if let Some(target_machine) = target_machine {
            object.insert("saved_polling_machine_id".to_owned(), target_machine);
        }
        if let Some(effect) = object.get_mut("effect").and_then(Value::as_object_mut) {
            effect.insert("conversion".to_owned(), json!("converted_named_pair"));
            effect.insert("transition_reading".to_owned(), json!("published"));
            effect.insert("limit_alarms".to_owned(), json!("may_evaluate"));
        }
        if let Some(proposed) = object.get_mut("proposed").and_then(Value::as_object_mut) {
            proposed.insert("applied".to_owned(), json!(true));
            proposed.insert("effect".to_owned(), json!("converted_named_pair"));
            proposed.insert("transition_reading".to_owned(), json!("published"));
            proposed.insert("limit_alarms".to_owned(), json!("may_evaluate"));
        }
        object.insert(
            "next_steps".to_owned(),
            json!(["fresh_named_measurement_before_paid_use"]),
        );
    }
    after
}

fn parse_uuid(value: Option<&Value>) -> Option<Uuid> {
    Uuid::parse_str(value?.as_str()?).ok()
}

fn parse_saved_lifecycle(value: &Value) -> Option<SavedLifecycleFacts> {
    let object = value.as_object()?;
    let mode = match object.get("mode")?.as_str()? {
        "none" => SavedLifecycleMode::None,
        "legacy" => SavedLifecycleMode::Legacy,
        "named" => SavedLifecycleMode::Named,
        _ => return None,
    };
    let polling_machine_id = match object.get("polling_machine_id")? {
        Value::Null => None,
        value => Some(parse_uuid(Some(value))?),
    };
    Some(SavedLifecycleFacts {
        mode,
        polling_machine_id,
    })
}

#[derive(Clone)]
pub(crate) struct LegacyConversionPin {
    pub(crate) selector: GoLegacyConversionSelector,
    pub(crate) restore_generation: Uuid,
    pub(crate) confirmation_id: Uuid,
    pub(crate) preview_id: String,
    pub(crate) expected: GoConversionExpectedView,
    pub(crate) saved_lifecycle: SavedLifecycleFacts,
    saved_origin: SavedOrigin,
    pub(crate) affected: GoConversionAffectedView,
    pub(crate) free_blocks: Vec<FreeBlockSnapshot>,
    pub(crate) projection: Value,
    pub(crate) revision: i64,
}

pub(crate) fn pin_from_basis(basis: &Value) -> Option<LegacyConversionPin> {
    let object = basis.as_object()?;
    if object.get("action")?.as_str()? != "convert" || object.get("kind")?.as_str()? != "conversion"
    {
        return None;
    }
    let target = object.get("target")?.as_object()?;
    let account = target.get("account")?.as_str()?.to_owned();
    if !valid_account(&account) {
        return None;
    }
    let selector = GoLegacyConversionSelector {
        account,
        polling_machine_id: parse_uuid(target.get("polling_machine_id"))?,
    };
    if selector.polling_machine_id.is_nil() {
        return None;
    }
    let restore_generation = parse_uuid(object.get("restore_generation"))?;
    let confirmation_id = parse_uuid(object.get("confirmation_id"))?;
    if restore_generation.is_nil() || confirmation_id.is_nil() {
        return None;
    }
    let preview_id = object.get("preview_id")?.as_str()?.to_owned();
    if preview_id.is_empty() || preview_id.len() > 128 {
        return None;
    }
    let expected: GoConversionExpectedView =
        serde_json::from_value(object.get("expected")?.clone()).ok()?;
    if expected.polling_machine_id != selector.polling_machine_id
        || expected.legacy_scopes.is_empty()
    {
        return None;
    }
    let saved_lifecycle = parse_saved_lifecycle(object.get("saved_lifecycle")?)?;
    let saved_origin = match object.get("saved_origin")? {
        Value::Null => SavedOrigin::Other,
        Value::String(origin) if origin == "fresh" => SavedOrigin::Fresh,
        Value::String(origin) if origin == "converted" => SavedOrigin::Converted,
        _ => return None,
    };
    let affected: GoConversionAffectedView =
        serde_json::from_value(object.get("affected")?.clone()).ok()?;
    let free_blocks: Vec<FreeBlockSnapshot> =
        serde_json::from_value(object.get("free_blocks")?.clone()).ok()?;
    let projection = object.get("projection")?.clone();
    if !projection.is_object() {
        return None;
    }
    let revision = object.get("revision")?.as_i64()?;
    if revision != js_safe_revision(&projection) {
        return None;
    }
    Some(LegacyConversionPin {
        selector,
        restore_generation,
        confirmation_id,
        preview_id,
        expected,
        saved_lifecycle,
        saved_origin,
        affected,
        free_blocks,
        projection,
        revision,
    })
}

pub(crate) fn confirmation_body(pin: &LegacyConversionPin) -> GoConversionConfirmBody {
    GoConversionConfirmBody {
        same_subscription: false,
        preview_id: pin.preview_id.clone(),
        confirmation_id: pin.confirmation_id,
        kind: GoConversionKind::Conversion,
        account: pin.selector.account.clone(),
        expected: pin.expected.clone(),
    }
}

pub(crate) fn change_matches(change: &super::SettingChange, expected: &EvidenceBinding) -> bool {
    change.snippet_id.is_none()
        && change.schedule_id.is_none()
        && change.base_revision == expected.visible_revision
        && change.before == expected.basis["projection"]
        && change.after == conversion_after(&change.before)
}

fn rule_dependency_key(
    owner: Uuid,
    machine: Uuid,
    harness: &str,
    group_kind: &str,
    provider_group: &str,
) -> String {
    format!("value:limit_rule:{owner}:{machine}:{harness}:{group_kind}:{provider_group}")
}

pub(crate) struct PreviewRuntime<'a> {
    pub(crate) registry: Option<&'a crate::session::Registry>,
    pub(crate) native_gate: bool,
    pub(crate) restore: Uuid,
}

async fn saved_lifecycle_state_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    account: &str,
) -> Result<SavedLifecycleState, sqlx::Error> {
    let row: Option<(String, String, Option<Uuid>)> = sqlx::query_as(
        "select q.mode, q.origin,
                case when m.owner_id = $1 then q.polling_machine_id else null end
           from quota_pair_lifecycle q
           left join machines m on m.id = q.polling_machine_id
          where q.owner_id = $1 and q.provider = 'opencode' and q.account = $2",
    )
    .bind(owner)
    .bind(account)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(match row {
        None => SavedLifecycleState {
            facts: SavedLifecycleFacts {
                mode: SavedLifecycleMode::None,
                polling_machine_id: None,
            },
            origin: SavedOrigin::Other,
        },
        Some((mode, origin, polling_machine_id)) => SavedLifecycleState {
            facts: SavedLifecycleFacts {
                mode: match mode.as_str() {
                    "named" => SavedLifecycleMode::Named,
                    "legacy" => SavedLifecycleMode::Legacy,
                    _ => SavedLifecycleMode::None,
                },
                polling_machine_id,
            },
            origin: match origin.as_str() {
                "fresh" => SavedOrigin::Fresh,
                "converted" => SavedOrigin::Converted,
                _ => SavedOrigin::Other,
            },
        },
    })
}

fn effect_claims(converted: bool, named: bool) -> (&'static str, &'static str, &'static str) {
    if converted {
        ("converted_named_pair", "unknown", "unknown")
    } else if named {
        ("registered_named_pair", "unknown", "unknown")
    } else {
        ("not_converted", "not_published", "not_evaluated")
    }
}

pub(crate) async fn build_preview(
    conn: &mut PgConnection,
    caller: &Caller,
    role: &RoleProjection,
    selector: &GoLegacyConversionSelector,
    confirmation_id: Option<Uuid>,
    limits: &LimitsConfig,
    runtime: PreviewRuntime<'_>,
) -> Result<PreviewOutcome, sqlx::Error> {
    let now = Utc::now();
    let saved = saved_lifecycle_state_in_tx(conn, caller.owner_id, &selector.account).await?;
    let native_registry = runtime.registry.filter(|_| runtime.native_gate);
    let before = native_registry.map(|registry| {
        go_conversion::live_evidence_snapshot(
            registry,
            caller.owner_id,
            runtime.restore,
            selector.polling_machine_id,
        )
    });
    let body = GoConversionPreviewBody {
        kind: GoConversionKind::Conversion,
        account: selector.account.clone(),
        polling_machine_id: selector.polling_machine_id,
        legacy_scopes: Vec::new(),
    };
    let preview = go_sources::conversion_preview_with_confirmation_in_tx(
        conn,
        caller.owner_id,
        &body,
        confirmation_id,
        now,
        limits,
        native_registry.map(|registry| (registry, runtime.restore)),
    )
    .await;
    let view = match preview {
        Ok(view) => view,
        Err(GoSourcesError::Db(error)) => return Err(error),
        Err(_) => return Ok(None),
    };
    let after = native_registry.map(|registry| {
        go_conversion::live_evidence_snapshot(
            registry,
            caller.owner_id,
            runtime.restore,
            selector.polling_machine_id,
        )
    });
    if go_conversion::validate_final_evidence(&view, before, after).is_err() {
        return Ok(None);
    }
    let impact = impact_facts_in_tx(conn, caller, role, &view, now).await?;
    Ok(Some((view, saved, impact)))
}

pub(crate) struct LegacyConversionEvidence {
    pub(crate) projection: Value,
    pub(crate) revision: i64,
    pub(crate) binding: EvidenceBinding,
}

async fn dependency_keys(
    conn: &mut PgConnection,
    caller: &Caller,
    view: &GoConversionPreviewView,
) -> Result<Vec<String>, sqlx::Error> {
    let mut keys = BTreeSet::new();
    keys.insert(role_dependency_key(caller.conversation_id));
    keys.insert(machine_dependency_key(view.polling_machine_id));
    keys.insert(format!("value:routing:{}", caller.owner_id));
    keys.insert(format!(
        "value:go_legacy_scopes:{}:{}",
        caller.owner_id, view.account
    ));
    keys.insert(format!(
        "value:go_legacy_rules:{}:{}",
        caller.owner_id, view.account
    ));
    let mut scopes: BTreeSet<ScopeTuple> = BTreeSet::new();
    for scope in &view.legacy_scopes {
        keys.insert(format!(
            "value:go_legacy_free:{}:{}:{}",
            scope.machine_id, scope.harness, GO_SUBSCRIPTION
        ));
        scopes.insert((scope.machine_id, scope.harness.clone()));
    }
    let manual_scopes: Vec<ScopeTuple> = sqlx::query_as(
        "select distinct machine_id,harness from quota_binding_overrides
          where owner_id=$1 and target_kind='pair' and target_subscription=$2
            and target_account=$3
          order by machine_id,harness",
    )
    .bind(caller.owner_id)
    .bind(GO_SUBSCRIPTION)
    .bind(&view.account)
    .fetch_all(&mut *conn)
    .await?;
    scopes.extend(manual_scopes);
    for (machine_id, harness) in &scopes {
        keys.insert(machine_dependency_key(*machine_id));
        keys.insert(format!("value:go_scope:{}:{}", machine_id, harness));
        keys.insert(format!(
            "value:go_legacy_rules_scope:{}:{}:{}",
            caller.owner_id, machine_id, harness
        ));
        keys.insert(format!(
            "value:go_legacy_chats:{}:{}:{}",
            caller.owner_id, machine_id, harness
        ));
        keys.insert(format!(
            "value:go_legacy_schedules_machine:{}:{}",
            caller.owner_id, machine_id
        ));
    }
    for chat in &view.affected.chats {
        keys.insert(role_dependency_key(chat.conversation_id));
        keys.insert(machine_dependency_key(chat.machine_id));
        keys.insert(format!(
            "value:go_legacy_schedules_chat:{}:{}",
            caller.owner_id, chat.conversation_id
        ));
    }
    for rule in &view.affected.rules {
        keys.insert(machine_dependency_key(rule.machine_id));
        keys.insert(rule_dependency_key(
            caller.owner_id,
            rule.machine_id,
            &rule.harness,
            &rule.group_kind,
            &rule.provider_group,
        ));
    }
    for schedule in &view.affected.schedules {
        keys.insert(format!("value:schedule:{}", schedule.schedule_id));
        if let Some(schedule) =
            crate::schedules::get(&mut *conn, caller.owner_id, schedule.schedule_id).await?
        {
            match &schedule.target {
                crate::schedules::ScheduleTarget::ExistingSession { conversation_id }
                | crate::schedules::ScheduleTarget::SessionReport { conversation_id } => {
                    keys.insert(role_dependency_key(*conversation_id));
                }
                crate::schedules::ScheduleTarget::NewSession { machine_id, .. } => {
                    keys.insert(machine_dependency_key(*machine_id));
                }
            }
        }
    }
    Ok(keys.into_iter().collect())
}

pub(crate) async fn evidence_from_view(
    conn: &mut PgConnection,
    caller: &Caller,
    selector: &GoLegacyConversionSelector,
    saved: SavedLifecycleState,
    restore: Uuid,
    view: &GoConversionPreviewView,
    impact: &ImpactFacts,
) -> Result<Option<LegacyConversionEvidence>, sqlx::Error> {
    if !preview_ready(view) || !impact.incomplete.is_empty() {
        return Ok(None);
    }
    let projection = projection_for(view, selector, saved, impact);
    let revision = js_safe_revision(&projection);
    let mut basis = json!({
        "action": "convert",
        "kind": "conversion",
        "target": {
            "account": selector.account,
            "polling_machine_id": selector.polling_machine_id,
        },
        "confirmation_id": view.confirmation_id,
        "preview_id": view.preview_id,
        "expected": view.expected,
        "saved_lifecycle": {
            "mode": saved.facts.mode.as_str(),
            "polling_machine_id": saved.facts.polling_machine_id,
        },
        "saved_origin": saved.origin.as_str(),
        "affected": view.affected,
        "free_blocks": impact.free_blocks,
        "projection": projection,
        "revision": revision,
        "restore_generation": restore,
    });
    let keys = dependency_keys(conn, caller, view).await?;
    settings_evidence::attach_dependencies(conn, &mut basis, &keys).await?;
    let binding = EvidenceBinding {
        kind: KIND.to_owned(),
        resource_id: Some(selector.polling_machine_id),
        projection_hash: settings_evidence::projection_hash(&projection, revision),
        visible_revision: revision,
        basis,
        access_fingerprint: access_fingerprint(caller.owner_id),
    };
    Ok(Some(LegacyConversionEvidence {
        projection,
        revision,
        binding,
    }))
}

fn verify_view_binding(
    view: &GoConversionPreviewView,
    saved: SavedLifecycleState,
    impact: &ImpactFacts,
    selector: &GoLegacyConversionSelector,
    restore: Uuid,
    expected: &EvidenceBinding,
    owner: Uuid,
) -> Option<LegacyConversionPin> {
    if expected.kind != KIND
        || expected.resource_id != Some(selector.polling_machine_id)
        || expected.access_fingerprint != access_fingerprint(owner)
    {
        return None;
    }
    let pin = pin_from_basis(&expected.basis)?;
    if pin.selector != *selector
        || pin.restore_generation != restore
        || !preview_ready(view)
        || !impact.incomplete.is_empty()
        || view.confirmation_id != pin.confirmation_id
        || view.preview_id != pin.preview_id
        || view.expected != pin.expected
        || saved.facts != pin.saved_lifecycle
        || saved.origin != pin.saved_origin
        || view.affected != pin.affected
        || impact.free_blocks != pin.free_blocks
    {
        return None;
    }
    let projection = projection_for(view, selector, saved, impact);
    let revision = js_safe_revision(&projection);
    if projection != pin.projection
        || revision != pin.revision
        || expected.visible_revision != revision
        || settings_evidence::projection_hash(&projection, revision) != expected.projection_hash
        || expected.basis["projection"] != projection
    {
        return None;
    }
    Some(pin)
}

pub(crate) async fn revalidate(
    conn: &mut PgConnection,
    caller: &Caller,
    role: &RoleProjection,
    expected: &EvidenceBinding,
    runtime: go_native_pair::NativePairRuntime<'_>,
    limits: &LimitsConfig,
) -> Result<bool, sqlx::Error> {
    if expected.kind != KIND || !role.can_propose {
        return Ok(false);
    }
    let Some(registry) = runtime.registry else {
        return Ok(false);
    };
    if !runtime.direct_poll || !registry.go_direct_poll() {
        return Ok(false);
    }
    let Some(pin) = pin_from_basis(&expected.basis) else {
        return Ok(false);
    };
    let db_restore = match restore_generation(conn).await {
        Ok(value) => value,
        Err(sqlx::Error::RowNotFound) => return Ok(false),
        Err(error) => return Err(error),
    };
    if db_restore != pin.restore_generation
        || runtime
            .restore_generation
            .is_some_and(|restore| restore != db_restore)
    {
        return Ok(false);
    }
    let native_gate = runtime.gate_enabled && registry.schedule_release.go_native_execution();
    let Some((view, saved, impact)) = build_preview(
        conn,
        caller,
        role,
        &pin.selector,
        Some(pin.confirmation_id),
        limits,
        PreviewRuntime {
            registry: Some(registry),
            native_gate,
            restore: db_restore,
        },
    )
    .await?
    else {
        return Ok(false);
    };
    if verify_view_binding(
        &view,
        saved,
        &impact,
        &pin.selector,
        db_restore,
        expected,
        caller.owner_id,
    )
    .is_none()
    {
        return Ok(false);
    }
    settings_evidence::dependencies_live_match(conn, &expected.basis).await
}

fn sorted_scope_tuples(scopes: &[crate::go_sources::GoLegacyScopeView]) -> Vec<ScopeTuple> {
    let mut out: Vec<ScopeTuple> = scopes
        .iter()
        .map(|scope| (scope.machine_id, scope.harness.clone()))
        .collect();
    out.sort();
    out.dedup();
    out
}

pub(crate) async fn verify_applied_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    expected: &EvidenceBinding,
    pin: &LegacyConversionPin,
) -> Result<bool, sqlx::Error> {
    let Some(stored) = expected.basis["dependencies"].as_object() else {
        return Ok(false);
    };
    let enabled_schedules: BTreeSet<Uuid> = pin
        .affected
        .schedules
        .iter()
        .filter(|schedule| schedule.enabled)
        .map(|schedule| schedule.schedule_id)
        .collect();
    for (key, stored_generation) in stored {
        let Some(stored_generation) = stored_generation.as_i64() else {
            return Ok(false);
        };
        let current: Option<i64> = sqlx::query_scalar(
            "select generation from settings_dependency_generations where scope_key=$1",
        )
        .bind(key)
        .fetch_optional(&mut *conn)
        .await?;
        let current = current.unwrap_or(0);
        let expected_generation = if key
            .strip_prefix("value:schedule:")
            .and_then(|id| Uuid::parse_str(id).ok())
            .is_some_and(|id| enabled_schedules.contains(&id))
        {
            stored_generation + 1
        } else {
            stored_generation
        };
        if current != expected_generation {
            return Ok(false);
        }
    }
    for schedule in &pin.affected.schedules {
        let row: Option<(bool, i64)> =
            sqlx::query_as("select enabled,revision from schedules where id=$1 and owner_id=$2")
                .bind(schedule.schedule_id)
                .bind(owner)
                .fetch_optional(&mut *conn)
                .await?;
        let expected_revision = schedule.revision + i64::from(schedule.enabled);
        if !matches!(row, Some((enabled, revision)) if !enabled && revision == expected_revision) {
            return Ok(false);
        }
    }
    let scopes =
        quota_lifecycle::legacy_go_scopes_in_tx(&mut *conn, owner, &pin.selector.account).await?;
    let expected_scopes: Vec<ScopeTuple> = sorted_scope_tuples(&pin.expected.legacy_scopes);
    let current_scopes: Vec<ScopeTuple> = {
        let mut out: Vec<ScopeTuple> = scopes
            .iter()
            .map(|scope| (scope.machine_id, scope.harness.clone()))
            .collect();
        out.sort();
        out.dedup();
        out
    };
    if current_scopes != expected_scopes {
        return Ok(false);
    }
    let lifecycle: Option<LifecycleRow> = sqlx::query_as(
        "select mode,origin,confirmation_id,polling_machine_id
           from quota_pair_lifecycle
          where owner_id=$1 and provider='opencode' and account=$2",
    )
    .bind(owner)
    .bind(&pin.selector.account)
    .fetch_optional(&mut *conn)
    .await?;
    if !matches!(
        lifecycle,
        Some((mode, origin, Some(confirmation), Some(machine)))
            if mode == "named"
                && origin == "converted"
                && confirmation == pin.confirmation_id
                && machine == pin.selector.polling_machine_id
    ) {
        return Ok(false);
    }
    let mapped: Vec<ScopeTuple> = sqlx::query_as(
        "select machine_id,harness from quota_pair_legacy_scopes
          where owner_id=$1 and provider='opencode' and account=$2
          order by machine_id,harness",
    )
    .bind(owner)
    .bind(&pin.selector.account)
    .fetch_all(&mut *conn)
    .await?;
    if mapped != expected_scopes {
        return Ok(false);
    }
    let Some(pair) =
        crate::quota_identity::QuotaPair::new(GO_SUBSCRIPTION, &pin.selector.account).ok()
    else {
        return Ok(false);
    };
    let free_scopes: Vec<LegacyFreeScope> = expected_scopes
        .iter()
        .map(|(machine_id, harness)| LegacyFreeScope {
            machine_id: *machine_id,
            harness: harness.clone(),
        })
        .collect();
    let mut snapshot = crate::quota_snapshot::load_snapshot_in_tx(&mut *conn, owner).await?;
    if !snapshot.named_pairs.remove(&pair) {
        return Ok(false);
    }
    for (machine_id, harness) in &expected_scopes {
        let key = (*machine_id, harness.clone());
        if snapshot.converted_legacy.get(&key) != Some(&pair) {
            return Ok(false);
        }
        snapshot.converted_legacy.remove(&key);
    }
    let chats = quota_lifecycle::legacy_go_affected_chats_with_snapshot_in_tx(
        &mut *conn,
        owner,
        &pair,
        &free_scopes,
        &snapshot,
    )
    .await?;
    let mut current_chats: Vec<LegacyChatTuple> = chats;
    current_chats.sort_by_key(|chat| chat.0);
    let mut pinned_chats: Vec<LegacyChatTuple> = pin
        .affected
        .chats
        .iter()
        .map(|chat| {
            (
                chat.conversation_id,
                chat.title.clone(),
                chat.machine_id,
                chat.harness.clone(),
                chat.model.clone(),
            )
        })
        .collect();
    pinned_chats.sort_by_key(|chat| chat.0);
    if current_chats != pinned_chats {
        return Ok(false);
    }
    let chat_ids: Vec<Uuid> = pinned_chats.iter().map(|chat| chat.0).collect();
    let schedules = quota_lifecycle::legacy_go_affected_schedules_with_snapshot_in_tx(
        &mut *conn,
        owner,
        &pair,
        &free_scopes,
        &chat_ids,
        &snapshot,
    )
    .await?;
    let mut current_schedule_ids: Vec<Uuid> =
        schedules.iter().map(|schedule| schedule.id).collect();
    current_schedule_ids.sort();
    let mut pinned_schedule_ids: Vec<Uuid> = pin
        .affected
        .schedules
        .iter()
        .map(|schedule| schedule.schedule_id)
        .collect();
    pinned_schedule_ids.sort();
    if current_schedule_ids != pinned_schedule_ids {
        return Ok(false);
    }
    let rules =
        go_sources::affected_rules_in_tx(&mut *conn, owner, &pin.selector.account, &free_scopes)
            .await?;
    if rules != pin.affected.rules {
        return Ok(false);
    }
    let current_free =
        free_blocks_in_tx(&mut *conn, &pin.expected.legacy_scopes, Utc::now()).await?;
    Ok(current_free == pin.free_blocks)
}

fn answer_for(
    role: &RoleProjection,
    projection: Value,
    observed: &str,
    complete: bool,
    notice: &str,
) -> Value {
    let revision = js_safe_revision(&projection);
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
        "observed_at": observed.to_owned(),
        "saved": projection.clone(),
        "effective": projection.clone(),
        "provenance": {
            "source": "live",
            "saved": false,
            "defaulted": false,
            "scope": "owner",
            "observed_at": observed,
            "basis": "go_legacy_conversion_live",
            "default_name": null,
            "effective_basis": "owner_visible_legacy_conversion",
        },
        "value": projection,
        "value_complete": complete,
        "selected": null,
        "next_cursor": null,
        "read_proof": null,
        "notice": notice,
    })
}

pub(super) async fn read_go_legacy_conversion(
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
    if args.go_account.is_some() {
        return Err(invalid("go_account is only for the go_profiles setting"));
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
    if args.limit.is_some() || args.cursor.is_some() {
        return Err(invalid(
            "limit and cursor are not used by go_legacy_conversion",
        ));
    }
    let Some(selector_args) = args.go_legacy_conversion.as_ref() else {
        return Err(invalid(
            "go_legacy_conversion needs a selector {kind:\"conversion\", account, polling_machine_id}",
        ));
    };
    let selector = parse_selector(selector_args)?;
    let role = current_role(conn, caller).await?;
    if !role.can_propose {
        return Err(ToolError::with_message(
            ToolErrorCode::ReadOnlySession,
            "go_legacy_conversion is available only to a live root session with owner settings proposal authority",
        ));
    }
    let Some(live) = go_live else {
        return Err(capability_missing());
    };
    if !live.direct_poll || !context.registry.go_direct_poll() {
        return Err(capability_missing());
    }
    let restore = restore_generation(conn)
        .await
        .map_err(|error| match error {
            sqlx::Error::RowNotFound => not_found(),
            error => error.into(),
        })?;
    if live.restore_generation != restore {
        return Err(capability_missing());
    }
    let known_machine: bool =
        sqlx::query_scalar("select exists(select 1 from machines where id=$1 and owner_id=$2)")
            .bind(selector.polling_machine_id)
            .bind(caller.owner_id)
            .fetch_one(&mut *conn)
            .await?;
    if !known_machine {
        return Err(invalid(
            "go_legacy_conversion polling_machine_id is not a known owner machine",
        ));
    }
    let native_gate = live.enabled && context.registry.schedule_release.go_native_execution();
    let Some((view, saved, impact)) = build_preview(
        conn,
        caller,
        &role,
        &selector,
        None,
        context.limits.as_ref(),
        PreviewRuntime {
            registry: Some(&context.registry),
            native_gate,
            restore,
        },
    )
    .await?
    else {
        return Err(settings_evidence::refresh_error());
    };
    let observed = observed_wire(observed_at(conn).await?);
    if !impact.incomplete.is_empty() {
        let projection =
            projection_incomplete(&view, &selector, saved, &impact, &impact.incomplete);
        let mut answer = answer_for(
            &role,
            projection,
            &observed,
            false,
            "Влияние перевода неполно из-за скрытых или невидимых элементов; показаны счётчики только доступных элементов, доказательство и предложение недоступны.",
        );
        answer["value"]["notice"] = json!(
            "Влияние перевода неполно из-за скрытых или невидимых элементов; показаны счётчики только доступных элементов, доказательство и предложение недоступны."
        );
        settings_evidence::mark_read_incomplete(
            conn,
            caller,
            KIND,
            Some(selector.polling_machine_id),
        )
        .await?;
        return Ok(answer);
    }
    let ready = preview_ready(&view);
    let projection = projection_for(&view, &selector, saved, &impact);
    let mut answer = answer_for(&role, projection, &observed, ready, NOTICE);
    if wire_len(&answer)? > MAX_SETTINGS_PAGE_BYTES
        || (ready && wire_len(&answer)? + 128 > MAX_SETTINGS_PAGE_BYTES)
    {
        let projection =
            projection_incomplete(&view, &selector, saved, &impact, &["response_budget"]);
        let mut answer = answer_for(
            &role,
            projection,
            &observed,
            false,
            "Полный охват перевода не помещается в ответ; показаны счётчики только доступных элементов, доказательство и предложение недоступны.",
        );
        answer["value"]["notice"] = json!(
            "Полный охват перевода не помещается в ответ; показаны счётчики только доступных элементов, доказательство и предложение недоступны."
        );
        settings_evidence::mark_read_incomplete(
            conn,
            caller,
            KIND,
            Some(selector.polling_machine_id),
        )
        .await?;
        return Ok(answer);
    }
    if !ready {
        return Ok(answer);
    }
    let Some(evidence) =
        evidence_from_view(conn, caller, &selector, saved, restore, &view, &impact).await?
    else {
        return Err(settings_evidence::refresh_error());
    };
    let role_fingerprint = role.rights_fingerprint(caller.owner_id, caller.conversation_id);
    let proof =
        settings_evidence::issue_read_proof(conn, caller, &role_fingerprint, &evidence.binding)
            .await?;
    answer["read_proof"] = json!(proof);
    if wire_len(&answer)? > MAX_SETTINGS_PAGE_BYTES {
        settings_evidence::mark_read_incomplete(
            conn,
            caller,
            KIND,
            Some(selector.polling_machine_id),
        )
        .await?;
        answer["value_complete"] = json!(false);
        answer["actions"] = json!(["read"]);
        answer["read_proof"] = Value::Null;
    }
    Ok(answer)
}
