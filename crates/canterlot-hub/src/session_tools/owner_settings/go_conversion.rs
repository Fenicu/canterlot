//! Безопасный предпросмотр перехода или восстановления пары Go через
//! `settings.read`. Только чтение в существующей транзакции вызывающего:
//! без подтверждения, доказательства, записи или запуска.

use std::collections::{BTreeMap, BTreeSet};

use canterlot_proto::limits::valid_account;
use chrono::SecondsFormat;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::*;
use crate::go_sources::{
    self, GoAccountStatus, GoConversionKind, GoConversionPreviewBody, GoConversionPreviewView,
    GoSourcesError,
};

pub(crate) const SETTING_ID: &str = "go_conversion";
pub(crate) const TITLE: &str = "Предпросмотр перехода Go";
const DESCRIPTION: &str = "Безопасный предпросмотр перехода, новой пары или восстановления Go без записи, подтверждения и доказательства";
const NOTICE: &str = "Только чтение: предпросмотр ничего не меняет и не подтверждает. Решение и отдельные действия остаются у владельца в приложении.";
const MAX_BLOCKERS: usize = 32;
const MAX_BLOCKERS_MINIMAL: usize = 8;
const MAX_SCOPES: usize = 32;
const MAX_SCOPES_MINIMAL: usize = 4;
const MAX_SUMMARY_ITEMS: usize = 8;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GoConversionSelectorArgs {
    pub(crate) kind: GoConversionKind,
    pub(crate) account: String,
    pub(crate) polling_machine_id: Uuid,
}

fn wire_time(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn safe_code(raw: &str) -> String {
    if !raw.is_empty()
        && raw.len() <= 64
        && raw
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
    {
        raw.to_owned()
    } else {
        "other".to_owned()
    }
}

fn kind_name(kind: GoConversionKind) -> &'static str {
    match kind {
        GoConversionKind::Fresh => "fresh",
        GoConversionKind::Conversion => "conversion",
        GoConversionKind::Recovery => "recovery",
    }
}

fn status_name(status: GoAccountStatus) -> &'static str {
    match status {
        GoAccountStatus::Ready => "ready",
        GoAccountStatus::Conflicted => "conflicted",
        GoAccountStatus::Missing => "missing",
        GoAccountStatus::Stale => "stale",
    }
}

fn map_error(error: GoSourcesError) -> ToolError {
    match error {
        GoSourcesError::Invalid(reason) => invalid(format!("go_conversion: {reason}")),
        GoSourcesError::Db(error) => error.into(),
        _ => ToolError::with_message(ToolErrorCode::Internal, "go_conversion_unavailable"),
    }
}

fn live_evidence_snapshot(
    context: &ToolContext,
    owner: Uuid,
    restore: Uuid,
    machine: Uuid,
) -> Value {
    let connection = context.registry.connection_id(machine);
    let mut catalog = json!({
        "present": false,
        "incarnation": null,
        "report_generation": null,
    });
    let mut start_data = None;
    if let Some(control) = connection
        && let Some(snapshot) = context
            .registry
            .native_catalog_snapshot(owner, machine, control, restore)
    {
        catalog = json!({
            "present": true,
            "incarnation": snapshot.incarnation,
            "report_generation": snapshot.report_generation,
        });
        start_data = context
            .registry
            .go_native_start_data(crate::session::NativeCommandScope {
                owner,
                machine,
                connection: control,
                restore,
                incarnation: snapshot.incarnation,
                report_generation: snapshot.report_generation,
            });
    }
    json!({
        "native_gate": context.registry.schedule_release.go_native_execution(),
        "connection": connection,
        "catalog": catalog,
        "start_data": start_data,
    })
}

fn add_group(map: &mut BTreeMap<String, usize>, raw: &str, altered: &mut bool) {
    let key = safe_code(raw);
    if key != raw {
        *altered = true;
    }
    *map.entry(key).or_default() += 1;
}

fn bounded_groups(map: &BTreeMap<String, usize>, field: &str, limit: usize) -> (Vec<Value>, bool) {
    let complete = map.len() <= limit;
    let entries = map
        .iter()
        .take(limit)
        .map(|(key, count)| json!({field: key, "count": count}))
        .collect();
    (entries, complete)
}

struct Projected {
    value: Value,
    saved: Value,
    proposed: Value,
    complete: bool,
}

fn project(
    view: &GoConversionPreviewView,
    selector: &GoConversionSelectorArgs,
    minimal: bool,
    response_budget: bool,
) -> Projected {
    let mut incomplete: Vec<&'static str> = Vec::new();
    if response_budget {
        incomplete.push("response_budget");
    }
    let all_codes: BTreeSet<String> = view
        .blockers
        .iter()
        .map(|blocker| safe_code(&blocker.code))
        .collect();
    let pending_present = [
        "poll_in_flight",
        "turn_in_flight",
        "command_in_flight",
        "input_in_flight",
        "schedule_in_flight",
    ]
    .iter()
    .any(|code| all_codes.contains(*code));
    let status = status_name(view.status);
    let kind = kind_name(view.kind);
    let pending_work = if pending_present {
        "present"
    } else if view.kind == GoConversionKind::Conversion && view.status == GoAccountStatus::Ready {
        "not_detected"
    } else {
        "unknown"
    };
    let blocker_limit = if minimal {
        MAX_BLOCKERS_MINIMAL
    } else {
        MAX_BLOCKERS
    };
    let blockers_truncated = all_codes.len() > blocker_limit;
    if blockers_truncated {
        incomplete.push("blockers_truncated");
    }
    let codes: Vec<String> = all_codes.iter().take(blocker_limit).cloned().collect();
    let blockers: Vec<Value> = codes.iter().map(|code| json!({"code": code})).collect();

    let scope_limit = if minimal {
        MAX_SCOPES_MINIMAL
    } else {
        MAX_SCOPES
    };
    let scopes_truncated = view.required_legacy_scopes.len() > scope_limit;
    if scopes_truncated {
        incomplete.push("required_legacy_scopes_truncated");
    }
    let scopes: Vec<Value> = view
        .required_legacy_scopes
        .iter()
        .take(scope_limit)
        .map(|scope| {
            json!({
                "machine_id": scope.machine_id,
                "machine_name": super::go_profiles::safe_name(
                    scope.machine_name.as_deref().unwrap_or(""),
                ),
                "harness": safe_code(&scope.harness),
            })
        })
        .collect();

    let mut chat_groups = BTreeMap::new();
    let mut chat_altered = false;
    for chat in &view.affected.chats {
        add_group(&mut chat_groups, &chat.harness, &mut chat_altered);
    }
    let mut rule_harnesses = BTreeMap::new();
    let mut rule_kinds = BTreeMap::new();
    let mut rules_altered = false;
    for rule in &view.affected.rules {
        add_group(&mut rule_harnesses, &rule.harness, &mut rules_altered);
        add_group(&mut rule_kinds, &rule.group_kind, &mut rules_altered);
    }
    let summary_limit = if minimal { 0 } else { MAX_SUMMARY_ITEMS };
    let (chats_by_harness, chats_bounded) = bounded_groups(&chat_groups, "harness", summary_limit);
    let (rules_by_harness, rules_harness_bounded) =
        bounded_groups(&rule_harnesses, "harness", summary_limit);
    let (rules_by_group_kind, rules_kind_bounded) =
        bounded_groups(&rule_kinds, "group_kind", summary_limit);
    let chats_complete = chats_bounded && !chat_altered;
    let rules_complete = rules_harness_bounded && rules_kind_bounded && !rules_altered;
    if !chats_complete {
        incomplete.push("chat_summary_incomplete");
    }
    if !rules_complete {
        incomplete.push("rule_summary_incomplete");
    }
    let enabled_schedules = view
        .affected
        .schedules
        .iter()
        .filter(|schedule| schedule.enabled)
        .count();
    let affected_complete = chats_complete && rules_complete;
    let affected = json!({
        "chats": {
            "count": view.affected.chats.len(),
            "by_harness": chats_by_harness,
            "complete": chats_complete,
        },
        "rules": {
            "count": view.affected.rules.len(),
            "by_harness": rules_by_harness,
            "by_group_kind": rules_by_group_kind,
            "complete": rules_complete,
        },
        "schedules": {
            "count": view.affected.schedules.len(),
            "enabled": enabled_schedules,
            "disabled": view.affected.schedules.len().saturating_sub(enabled_schedules),
        },
        "complete": affected_complete,
    });

    let lifecycle = if all_codes.contains("already_named") {
        "named"
    } else if view.expected.lifecycle_updated_at.is_some() {
        "legacy"
    } else {
        "none"
    };
    let saved = json!({
        "account": view.account,
        "polling_machine_id": view.polling_machine_id,
        "lifecycle": lifecycle,
        "required_legacy_scopes_count": view.required_legacy_scopes.len(),
        "required_legacy_scopes_complete": !scopes_truncated,
        "selected_legacy_scopes_count": view.legacy_scopes.len(),
    });
    let effect = match view.kind {
        GoConversionKind::Fresh => "register_named_pair",
        GoConversionKind::Conversion => "convert_legacy_pair",
        GoConversionKind::Recovery => "recover_unused_pair",
    };
    let proposed = json!({
        "kind": kind,
        "applied": false,
        "requires_owner_confirmation": true,
        "confirmation_via_mcp": false,
        "effect": effect,
        "status": status,
        "pending_work": pending_work,
        "paid_readiness": "not_established",
        "affected_complete": affected_complete,
    });

    let mut value = json!({
        "kind": kind,
        "target": {
            "account": view.account,
            "polling_machine_id": selector.polling_machine_id,
            "polling_machine_name": super::go_profiles::safe_name(
                view.polling_machine_name.as_deref().unwrap_or(""),
            ),
        },
        "status": status,
        "blockers": blockers,
        "blocker_codes": codes,
        "blockers_complete": !blockers_truncated,
        "prerequisites": all_codes.iter().take(blocker_limit).cloned().collect::<Vec<_>>(),
        "saved": saved.clone(),
        "proposed": proposed.clone(),
        "required_legacy_scopes": scopes,
        "required_legacy_scopes_complete": !scopes_truncated,
        "affected": affected,
        "pending_work": pending_work,
        "paid_readiness": "not_established",
        "limitations": [
            "read_only_preview",
            "owner_confirmation_required",
            "no_mcp_approval_or_proof",
            "paid_readiness_not_established",
        ],
        "incomplete": incomplete,
    });
    if view.kind == GoConversionKind::Recovery {
        value["recovery"] = json!({
            "evidence_ready": view.status == GoAccountStatus::Ready,
            "subscription_continuity": {
                "confirmed": false,
                "owner_only": true,
                "available_via_mcp": false,
            },
            "history": "retained",
            "prohibitions": "retained",
            "permissions": "reset",
            "future_steps": [
                {
                    "code": "owner_confirm_subscription_continuity",
                    "owner_only": true,
                    "available_via_mcp": false,
                    "performed": false,
                },
                {
                    "code": "separate_legacy_retirement_after_machine_checks",
                    "available_via_mcp": false,
                    "performed": false,
                },
                {"code": "named_measurement", "performed": false},
                {
                    "code": "explicit_native_pair_approval_without_auto_or_delegates",
                    "performed": false,
                },
                {"code": "fresh_measurement_before_paid_use", "performed": false},
            ],
        });
    }
    let complete = value
        .get("incomplete")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty);
    Projected {
        value,
        saved,
        proposed,
        complete,
    }
}

fn response_value(projected: Projected, observed: &str) -> Value {
    json!({
        "setting": SETTING_ID,
        "title": TITLE,
        "description": DESCRIPTION,
        "family": "limits",
        "family_title": "Лимиты",
        "scope": "owner",
        "effect": "live_read_only",
        "actions": ["read"],
        "form_version": 1,
        "revision": 0,
        "source": "live",
        "observed_at": observed.to_owned(),
        "saved": projected.saved,
        "effective": projected.proposed,
        "provenance": {
            "source": "live",
            "saved": false,
            "defaulted": false,
            "scope": "owner",
            "observed_at": observed,
            "basis": "go_conversion_preview",
            "default_name": null,
            "effective_basis": "read_only_conversion_preview",
        },
        "value": projected.value,
        "value_complete": projected.complete,
        "selected": null,
        "next_cursor": null,
        "read_proof": null,
        "notice": NOTICE,
    })
}

pub(super) async fn read_go_conversion(
    context: &ToolContext,
    caller: &Caller,
    args: SettingReadArgs,
    conn: &mut PgConnection,
    go_live: Option<GoLiveReadContext>,
) -> Result<Value, ToolError> {
    let role = current_role(conn, caller).await?;
    if !role.can_propose {
        return Err(ToolError::with_message(
            ToolErrorCode::ReadOnlySession,
            "go_conversion is available only to a live root session with owner settings proposal authority",
        ));
    }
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
    if args.limit.is_some() || args.cursor.is_some() {
        return Err(invalid("limit and cursor are not used by go_conversion"));
    }
    let Some(selector) = args.go_conversion else {
        return Err(invalid(
            "go_conversion needs a selector {kind, account, polling_machine_id}",
        ));
    };
    if !valid_account(&selector.account) || selector.polling_machine_id.is_nil() {
        return Err(invalid(
            "go_conversion selector needs a valid account and polling_machine_id",
        ));
    }
    let Some(live) = go_live else {
        return Err(ToolError::with_message(
            ToolErrorCode::CapabilityMissing,
            "go_conversion is unavailable without trusted live context",
        ));
    };
    let restore = restore_generation(conn)
        .await
        .map_err(|error| match error {
            sqlx::Error::RowNotFound => not_found(),
            error => error.into(),
        })?;
    if live.restore_generation != restore {
        return Err(ToolError::with_message(
            ToolErrorCode::CapabilityMissing,
            "go_conversion is unavailable without trusted live context",
        ));
    }
    let known_machine: bool =
        sqlx::query_scalar("select exists(select 1 from machines where id=$1 and owner_id=$2)")
            .bind(selector.polling_machine_id)
            .bind(caller.owner_id)
            .fetch_one(&mut *conn)
            .await?;
    if !known_machine {
        return Err(invalid(
            "go_conversion polling_machine_id is not a known owner machine",
        ));
    }
    let native_enabled = live.enabled && context.registry.schedule_release.go_native_execution();
    let before = native_enabled.then(|| {
        live_evidence_snapshot(
            context,
            caller.owner_id,
            restore,
            selector.polling_machine_id,
        )
    });
    let body = GoConversionPreviewBody {
        kind: selector.kind,
        account: selector.account.clone(),
        polling_machine_id: selector.polling_machine_id,
        legacy_scopes: Vec::new(),
    };
    let view = go_sources::preview_in_tx(
        conn,
        caller.owner_id,
        &body,
        Utc::now(),
        context.limits.as_ref(),
        native_enabled.then_some((&context.registry, restore)),
    )
    .await
    .map_err(map_error)?;
    if let Some(before) = before {
        let after = live_evidence_snapshot(
            context,
            caller.owner_id,
            restore,
            selector.polling_machine_id,
        );
        if before != after {
            return Err(refresh());
        }
    }
    let observed = wire_time(observed_at(conn).await?);
    let projected = project(&view, &selector, false, false);
    let response = response_value(projected, &observed);
    if wire_len(&response)? > MAX_SETTINGS_PAGE_BYTES {
        let projected = project(&view, &selector, true, true);
        let response = response_value(projected, &observed);
        if wire_len(&response)? > MAX_SETTINGS_PAGE_BYTES {
            return Err(ToolError::with_message(
                ToolErrorCode::Internal,
                "go_conversion_response_too_large",
            ));
        }
        return Ok(response);
    }
    Ok(response)
}
