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

pub(crate) fn safe_code(raw: &str) -> String {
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

pub(crate) fn status_name(status: GoAccountStatus) -> &'static str {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LiveCatalogFacts {
    incarnation: Uuid,
    report_generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LiveEvidenceFacts {
    native_gate: bool,
    connection: Option<Uuid>,
    catalog: Option<LiveCatalogFacts>,
    start_data: Option<Uuid>,
}

pub(crate) fn live_evidence_snapshot(
    registry: &crate::session::Registry,
    owner: Uuid,
    restore: Uuid,
    machine: Uuid,
) -> LiveEvidenceFacts {
    let connection = registry.connection_id(machine);
    let mut catalog = None;
    let mut start_data = None;
    if let Some(control) = connection
        && let Some(snapshot) = registry.native_catalog_snapshot(owner, machine, control, restore)
    {
        catalog = Some(LiveCatalogFacts {
            incarnation: snapshot.incarnation,
            report_generation: snapshot.report_generation,
        });
        start_data = registry.go_native_start_data(crate::session::NativeCommandScope {
            owner,
            machine,
            connection: control,
            restore,
            incarnation: snapshot.incarnation,
            report_generation: snapshot.report_generation,
        });
    }
    LiveEvidenceFacts {
        native_gate: registry.schedule_release.go_native_execution(),
        connection,
        catalog,
        start_data,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SavedLifecycleMode {
    None,
    Legacy,
    Named,
}

impl SavedLifecycleMode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Legacy => "legacy",
            Self::Named => "named",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SavedLifecycleFacts {
    pub(crate) mode: SavedLifecycleMode,
    pub(crate) polling_machine_id: Option<Uuid>,
}

pub(crate) async fn saved_lifecycle_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    account: &str,
) -> Result<SavedLifecycleFacts, sqlx::Error> {
    let row: Option<(String, Option<Uuid>)> = sqlx::query_as(
        "select q.mode,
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
        None => SavedLifecycleFacts {
            mode: SavedLifecycleMode::None,
            polling_machine_id: None,
        },
        Some((mode, polling_machine_id)) => SavedLifecycleFacts {
            mode: match mode.as_str() {
                "named" => SavedLifecycleMode::Named,
                "legacy" => SavedLifecycleMode::Legacy,
                _ => SavedLifecycleMode::None,
            },
            polling_machine_id,
        },
    })
}

fn requires_current_native_evidence(view: &GoConversionPreviewView) -> bool {
    view.kind == GoConversionKind::Recovery
        || (view.kind == GoConversionKind::Fresh && view.expected.launches.is_empty())
}

pub(crate) fn validate_final_evidence(
    view: &GoConversionPreviewView,
    before: Option<LiveEvidenceFacts>,
    after: Option<LiveEvidenceFacts>,
) -> Result<(), ToolError> {
    if let Some(before) = before {
        let Some(after) = after else {
            return Err(refresh());
        };
        if before != after {
            return Err(refresh());
        }
    }
    if view.status == GoAccountStatus::Ready && requires_current_native_evidence(view) {
        let Some(after) = after else {
            return Err(refresh());
        };
        if !after.native_gate
            || after.connection.is_none()
            || after.catalog.is_none()
            || after.start_data.is_none()
        {
            return Err(refresh());
        }
    }
    Ok(())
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
    saved_lifecycle: SavedLifecycleFacts,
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

    let saved = json!({
        "account": view.account,
        "polling_machine_id": saved_lifecycle.polling_machine_id,
        "lifecycle": saved_lifecycle.mode.as_str(),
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
    let saved_lifecycle = saved_lifecycle_in_tx(conn, caller.owner_id, &selector.account).await?;
    let native_enabled = live.enabled && context.registry.schedule_release.go_native_execution();
    let before = native_enabled.then(|| {
        live_evidence_snapshot(
            &context.registry,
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
    let after = before.map(|_| {
        live_evidence_snapshot(
            &context.registry,
            caller.owner_id,
            restore,
            selector.polling_machine_id,
        )
    });
    validate_final_evidence(&view, before, after)?;
    let observed = wire_time(observed_at(conn).await?);
    let projected = project(&view, &selector, saved_lifecycle, false, false);
    let response = response_value(projected, &observed);
    if wire_len(&response)? > MAX_SETTINGS_PAGE_BYTES {
        let projected = project(&view, &selector, saved_lifecycle, true, true);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::go_sources::{
        GoCatalogExpectationView, GoConversionAffectedChatView, GoConversionAffectedRuleView,
        GoConversionAffectedScheduleView, GoConversionAffectedView, GoConversionExpectedView,
    };
    use serde_json::{Value, json};

    fn synthetic_view(
        kind: GoConversionKind,
        status: GoAccountStatus,
        launch_count: usize,
    ) -> GoConversionPreviewView {
        let machine = Uuid::from_u128(0x100);
        GoConversionPreviewView {
            preview_id: "synthetic-preview".into(),
            confirmation_id: Uuid::from_u128(0x200),
            kind,
            account: "synthetic-account".into(),
            status,
            blockers: Vec::new(),
            polling_machine_id: machine,
            polling_machine_name: None,
            legacy_scopes: Vec::new(),
            required_legacy_scopes: Vec::new(),
            expected: GoConversionExpectedView {
                polling_machine_id: machine,
                legacy_scopes: Vec::new(),
                lifecycle_updated_at: None,
                source_profile_id: None,
                source_binding_revision: None,
                source_account_revision: None,
                snapshot_attempt: None,
                snapshot_hub_started_at: None,
                launches: (0..launch_count)
                    .map(|index| GoCatalogExpectationView {
                        harness: "opencode".into(),
                        generation: i64::try_from(index + 1).unwrap(),
                    })
                    .collect(),
                permission_revision: 0,
                turn_cost_revision: 0,
            },
            affected: GoConversionAffectedView {
                chats: Vec::new(),
                rules: Vec::new(),
                schedules: Vec::new(),
            },
            notice: String::new(),
        }
    }

    fn synthetic_facts(catalog: bool, start_data: bool) -> LiveEvidenceFacts {
        LiveEvidenceFacts {
            native_gate: true,
            connection: Some(Uuid::from_u128(0x300)),
            catalog: if catalog {
                Some(LiveCatalogFacts {
                    incarnation: Uuid::from_u128(0x400),
                    report_generation: 7,
                })
            } else {
                None
            },
            start_data: if start_data {
                Some(Uuid::from_u128(0x500))
            } else {
                None
            },
        }
    }

    fn assert_refresh(result: Result<(), ToolError>, label: &str) {
        let error = result.expect_err(label);
        assert_eq!(error.code, ToolErrorCode::InvalidArguments, "{label}");
        assert!(
            error.message.contains("refresh_selection"),
            "{label}: {}",
            error.message
        );
    }

    #[test]
    fn final_evidence_rejects_native_dependent_ready_without_current_data() {
        let matching_data = synthetic_facts(true, true);
        let missing_data = synthetic_facts(true, false);
        let missing_catalog = synthetic_facts(false, false);
        let gate_off = LiveEvidenceFacts {
            native_gate: false,
            ..matching_data
        };

        let recovery = synthetic_view(GoConversionKind::Recovery, GoAccountStatus::Ready, 0);
        let native_fresh = synthetic_view(GoConversionKind::Fresh, GoAccountStatus::Ready, 0);
        let managed_fresh = synthetic_view(GoConversionKind::Fresh, GoAccountStatus::Ready, 1);
        let conversion = synthetic_view(GoConversionKind::Conversion, GoAccountStatus::Ready, 1);

        assert!(
            validate_final_evidence(&recovery, Some(matching_data), Some(matching_data)).is_ok()
        );
        assert!(
            validate_final_evidence(&native_fresh, Some(matching_data), Some(matching_data))
                .is_ok()
        );

        for (label, view, facts) in [
            ("recovery absent data", &recovery, missing_data),
            ("fresh absent data", &native_fresh, missing_data),
            ("recovery missing catalog", &recovery, missing_catalog),
            ("fresh missing catalog", &native_fresh, missing_catalog),
            ("recovery gate off", &recovery, gate_off),
            ("fresh gate off", &native_fresh, gate_off),
        ] {
            assert_refresh(
                validate_final_evidence(view, Some(facts), Some(facts)),
                label,
            );
        }
        assert_refresh(
            validate_final_evidence(&recovery, None, None),
            "recovery without facts",
        );
        assert_refresh(
            validate_final_evidence(&native_fresh, None, None),
            "fresh without facts",
        );

        assert!(
            validate_final_evidence(&managed_fresh, Some(missing_data), Some(missing_data)).is_ok()
        );
        assert!(validate_final_evidence(&managed_fresh, None, None).is_ok());
        assert!(
            validate_final_evidence(&conversion, Some(missing_data), Some(missing_data)).is_ok()
        );
        assert!(validate_final_evidence(&conversion, None, None).is_ok());

        let blocked_recovery =
            synthetic_view(GoConversionKind::Recovery, GoAccountStatus::Missing, 0);
        let blocked_fresh = synthetic_view(GoConversionKind::Fresh, GoAccountStatus::Stale, 0);
        assert!(validate_final_evidence(&blocked_recovery, None, None).is_ok());
        assert!(
            validate_final_evidence(
                &blocked_recovery,
                Some(missing_catalog),
                Some(missing_catalog)
            )
            .is_ok()
        );
        assert!(
            validate_final_evidence(&blocked_fresh, Some(missing_data), Some(missing_data)).is_ok()
        );

        assert_refresh(
            validate_final_evidence(&conversion, Some(matching_data), Some(missing_data)),
            "conversion mismatch",
        );
        assert_refresh(
            validate_final_evidence(&managed_fresh, Some(missing_data), Some(matching_data)),
            "fresh managed mismatch",
        );
        assert_refresh(
            validate_final_evidence(&blocked_recovery, Some(matching_data), Some(missing_data)),
            "blocked mismatch",
        );
    }

    fn synthetic_bounded_view(
        group_count: usize,
        item_count: usize,
    ) -> (GoConversionPreviewView, Vec<String>) {
        let mut view = synthetic_view(GoConversionKind::Conversion, GoAccountStatus::Ready, 1);
        view.notice = "private-notice-marker".into();
        let mut markers = vec![
            view.preview_id.clone(),
            view.confirmation_id.to_string(),
            view.notice.clone(),
        ];
        let labels: Vec<String> = (0..group_count)
            .map(|index| format!("synthetic-harness-{index:02}"))
            .collect();
        for index in 0..item_count {
            let harness = labels[index % group_count].clone();
            let chat_id = Uuid::from_u128(0x1000 + index as u128);
            let machine_id = Uuid::from_u128(0x2000 + index as u128);
            let title = format!("private-chat-title-{index:02}");
            let model = format!("private-chat-model-{index:02}");
            let machine_name = format!("private-machine-name-{index:02}");
            let provider_group = format!("private-provider-group-{index:02}");
            let target_subscription = format!("private-target-subscription-{index:02}");
            let target_account = format!("private-target-account-{index:02}");
            markers.extend([
                chat_id.to_string(),
                machine_id.to_string(),
                title.clone(),
                model.clone(),
                machine_name.clone(),
                provider_group.clone(),
                target_subscription.clone(),
                target_account.clone(),
            ]);
            view.affected.chats.push(GoConversionAffectedChatView {
                conversation_id: chat_id,
                title,
                machine_id,
                machine_name: Some(machine_name),
                harness: harness.clone(),
                model,
            });
            view.affected.rules.push(GoConversionAffectedRuleView {
                machine_id,
                harness,
                group_kind: if index % 2 == 0 { "prefix" } else { "native" }.into(),
                provider_group,
                target_kind: "pair".into(),
                target_subscription: Some(target_subscription),
                target_account: Some(target_account),
                revision: i64::try_from(index + 1).unwrap(),
            });
        }
        let schedule_id = Uuid::from_u128(0x3000);
        markers.extend([schedule_id.to_string(), "private-schedule-name".into()]);
        view.affected
            .schedules
            .push(GoConversionAffectedScheduleView {
                schedule_id,
                name: "private-schedule-name".into(),
                enabled: true,
                revision: 7,
            });
        (view, markers)
    }

    fn synthetic_projection_response(view: &GoConversionPreviewView) -> Value {
        let selector = GoConversionSelectorArgs {
            kind: view.kind,
            account: view.account.clone(),
            polling_machine_id: view.polling_machine_id,
        };
        let saved = SavedLifecycleFacts {
            mode: SavedLifecycleMode::Legacy,
            polling_machine_id: None,
        };
        let projected = project(view, &selector, saved, false, false);
        response_value(projected, "2026-01-01T00:00:00.000Z")
    }

    #[test]
    fn go_conversion_projection_bounds_distinct_groups() {
        let (eight_view, eight_markers) = synthetic_bounded_view(8, 10);
        let response = synthetic_projection_response(&eight_view);
        assert_eq!(response["value_complete"], true);
        assert_eq!(response["value"]["incomplete"], json!([]));
        assert_eq!(response["value"]["affected"]["chats"]["count"], 10);
        let eight_chats = json!([
            {"harness": "synthetic-harness-00", "count": 2},
            {"harness": "synthetic-harness-01", "count": 2},
            {"harness": "synthetic-harness-02", "count": 1},
            {"harness": "synthetic-harness-03", "count": 1},
            {"harness": "synthetic-harness-04", "count": 1},
            {"harness": "synthetic-harness-05", "count": 1},
            {"harness": "synthetic-harness-06", "count": 1},
            {"harness": "synthetic-harness-07", "count": 1},
        ]);
        assert_eq!(
            response["value"]["affected"]["chats"]["by_harness"],
            eight_chats
        );
        assert_eq!(response["value"]["affected"]["chats"]["complete"], true);
        assert_eq!(response["value"]["affected"]["rules"]["count"], 10);
        assert_eq!(
            response["value"]["affected"]["rules"]["by_harness"],
            eight_chats
        );
        assert_eq!(
            response["value"]["affected"]["rules"]["by_group_kind"],
            json!([
                {"group_kind": "native", "count": 5},
                {"group_kind": "prefix", "count": 5}
            ])
        );
        assert_eq!(response["value"]["affected"]["rules"]["complete"], true);
        assert_eq!(response["value"]["affected"]["complete"], true);
        assert_eq!(
            response["value"]["affected"]["schedules"],
            json!({"count": 1, "enabled": 1, "disabled": 0})
        );
        assert_eq!(response["value"]["proposed"]["affected_complete"], true);
        let text = response.to_string();
        for marker in &eight_markers {
            assert!(!text.contains(marker), "leaked {marker}: {text}");
        }

        let (ten_view, ten_markers) = synthetic_bounded_view(10, 10);
        let response = synthetic_projection_response(&ten_view);
        assert_eq!(response["value_complete"], false);
        assert_eq!(
            response["value"]["incomplete"],
            json!(["chat_summary_incomplete", "rule_summary_incomplete"])
        );
        assert_eq!(response["value"]["affected"]["chats"]["count"], 10);
        let first_eight = Value::Array(
            (0..8)
                .map(
                    |index| json!({"harness": format!("synthetic-harness-{index:02}"), "count": 1}),
                )
                .collect(),
        );
        assert_eq!(
            response["value"]["affected"]["chats"]["by_harness"],
            first_eight
        );
        assert_eq!(response["value"]["affected"]["chats"]["complete"], false);
        assert_eq!(response["value"]["affected"]["rules"]["count"], 10);
        assert_eq!(
            response["value"]["affected"]["rules"]["by_harness"],
            first_eight
        );
        assert_eq!(
            response["value"]["affected"]["rules"]["by_group_kind"],
            json!([
                {"group_kind": "native", "count": 5},
                {"group_kind": "prefix", "count": 5}
            ])
        );
        assert_eq!(response["value"]["affected"]["rules"]["complete"], false);
        assert_eq!(response["value"]["affected"]["complete"], false);
        assert_eq!(
            response["value"]["affected"]["schedules"],
            json!({"count": 1, "enabled": 1, "disabled": 0})
        );
        assert_eq!(response["value"]["proposed"]["affected_complete"], false);
        let text = response.to_string();
        for marker in &ten_markers {
            assert!(!text.contains(marker), "leaked {marker}: {text}");
        }
    }
}
