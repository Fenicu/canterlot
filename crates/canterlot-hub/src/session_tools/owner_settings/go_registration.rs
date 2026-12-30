//! Явная регистрация новой именованной пары Go через карточку настроек.
//! Использует тот же расчёт предпросмотра и подтверждения, что прямой HTTP,
//! но хранит приватные идентификаторы и закреплённые факты только на хабе.

use std::collections::BTreeSet;

use canterlot_proto::limits::valid_account;
use chrono::SecondsFormat;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::go_conversion::{SavedLifecycleFacts, SavedLifecycleMode};
use super::*;
use crate::go_sources::{
    self, GoAccountStatus, GoConversionConfirmBody, GoConversionExpectedView, GoConversionKind,
    GoConversionPreviewBody, GoConversionPreviewView, GoSourcesError,
};

pub(crate) const SETTING_ID: &str = "go_registration";
pub(crate) const KIND: &str = "go_registration";
pub(crate) const TITLE: &str = "Регистрация именованной пары Go";

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GoRegistrationSelectorArgs {
    pub(crate) kind: String,
    pub(crate) account: String,
    pub(crate) polling_machine_id: Uuid,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GoRegistrationSelector {
    pub(crate) account: String,
    pub(crate) polling_machine_id: Uuid,
}

pub(crate) fn parse_selector(
    args: &GoRegistrationSelectorArgs,
) -> Result<GoRegistrationSelector, ToolError> {
    if args.kind != "fresh" {
        return Err(invalid("go_registration.kind must be fresh"));
    }
    if !valid_account(&args.account) || args.polling_machine_id.is_nil() {
        return Err(invalid(
            "go_registration needs a valid account and polling_machine_id",
        ));
    }
    Ok(GoRegistrationSelector {
        account: args.account.clone(),
        polling_machine_id: args.polling_machine_id,
    })
}

pub(crate) fn capability_missing() -> ToolError {
    ToolError::with_message(
        ToolErrorCode::CapabilityMissing,
        "go_registration is unavailable",
    )
}

pub(crate) fn access_fingerprint(owner: Uuid) -> String {
    settings_evidence::access_hash(json!({"owner": owner, "kind": KIND}))
}

fn observed_wire(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(crate) fn ready(view: &GoConversionPreviewView) -> bool {
    view.status == GoAccountStatus::Ready && view.blockers.is_empty()
}

pub(crate) fn blocker_codes(view: &GoConversionPreviewView) -> Vec<String> {
    let codes: BTreeSet<String> = view
        .blockers
        .iter()
        .map(|blocker| go_conversion::safe_code(&blocker.code))
        .collect();
    codes.into_iter().collect()
}

pub(crate) fn not_ready(view: &GoConversionPreviewView) -> ToolError {
    let codes = blocker_codes(view);
    if codes.is_empty() {
        invalid("go_registration_not_ready")
    } else {
        invalid(format!("go_registration_not_ready: {}", codes.join(",")))
    }
}

fn projection_for(
    view: &GoConversionPreviewView,
    selector: &GoRegistrationSelector,
    saved: SavedLifecycleFacts,
) -> Value {
    let ready = ready(view);
    let (registered, registration_effect, transition_reading, limit_alarms) = match saved.mode {
        SavedLifecycleMode::None => (false, "not_registered", "not_published", "not_evaluated"),
        SavedLifecycleMode::Legacy => (
            false,
            "legacy_pair_not_registered",
            "not_published",
            "not_evaluated",
        ),
        SavedLifecycleMode::Named => (true, "registered_named_pair", "unknown", "unknown"),
    };
    json!({
        "action": "register",
        "kind": "fresh",
        "registered": registered,
        "account": selector.account,
        "machine_id": selector.polling_machine_id,
        "machine_name": super::go_profiles::safe_name(
            view.polling_machine_name.as_deref().unwrap_or(""),
        ),
        "status": go_conversion::status_name(view.status),
        "lifecycle": saved.mode.as_str(),
        "saved_polling_machine_id": saved.polling_machine_id,
        "blockers": blocker_codes(view),
        "next_steps": if ready {
            json!(["owner_confirm_registration", "fresh_named_measurement_before_paid_use"])
        } else {
            json!(["resolve_blockers", "read_again"])
        },
        "unknowns": ["paid_readiness_not_established"],
        "affected": {
            "conversations": "unchanged",
            "routes": "unchanged",
            "pending_work": "unchanged",
            "schedules": "unchanged"
        },
        "effect": {
            "registration": registration_effect,
            "transition_reading": transition_reading,
            "limit_alarms": limit_alarms,
            "auto": "unchanged",
            "delegates": "unchanged",
            "native_approval": "unchanged",
            "native_execution": "unchanged",
            "routes": "unchanged",
            "queued_work": "unchanged",
            "paid_readiness": "not_established"
        },
        "paid_readiness": "not_established"
    })
}

pub(crate) fn registration_after(before: &Value) -> Value {
    let mut after = before.clone();
    if let Some(object) = after.as_object_mut() {
        let requested_machine = object.get("machine_id").cloned();
        object.insert("registered".to_owned(), json!(true));
        object.insert("lifecycle".to_owned(), json!("named"));
        if let Some(requested_machine) = requested_machine {
            object.insert("saved_polling_machine_id".to_owned(), requested_machine);
        }
        object.insert(
            "next_steps".to_owned(),
            json!(["fresh_named_measurement_before_paid_use"]),
        );
        if let Some(effect) = object.get_mut("effect").and_then(Value::as_object_mut) {
            effect.insert(
                "registration".to_owned(),
                json!("registered_named_fresh_pair"),
            );
            effect.insert("transition_reading".to_owned(), json!("published"));
            effect.insert("limit_alarms".to_owned(), json!("may_evaluate"));
        }
    }
    after
}

#[derive(Clone)]
pub(crate) struct RegistrationPin {
    pub(crate) selector: GoRegistrationSelector,
    pub(crate) restore_generation: Uuid,
    pub(crate) confirmation_id: Uuid,
    pub(crate) preview_id: String,
    pub(crate) expected: GoConversionExpectedView,
    pub(crate) saved_lifecycle: SavedLifecycleFacts,
    pub(crate) projection: Value,
    pub(crate) revision: i64,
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

pub(crate) fn pin_from_basis(basis: &Value) -> Option<RegistrationPin> {
    let object = basis.as_object()?;
    if object.get("action")?.as_str()? != "register" || object.get("kind")?.as_str()? != "fresh" {
        return None;
    }
    let target = object.get("target")?.as_object()?;
    let account = target.get("account")?.as_str()?.to_owned();
    if !valid_account(&account) {
        return None;
    }
    let selector = GoRegistrationSelector {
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
        || !expected.legacy_scopes.is_empty()
    {
        return None;
    }
    let saved_lifecycle = parse_saved_lifecycle(object.get("saved_lifecycle")?)?;
    let projection = object.get("projection")?.clone();
    if !projection.is_object() {
        return None;
    }
    let revision = object.get("revision")?.as_i64()?;
    if revision != js_safe_revision(&projection) {
        return None;
    }
    Some(RegistrationPin {
        selector,
        restore_generation,
        confirmation_id,
        preview_id,
        expected,
        saved_lifecycle,
        projection,
        revision,
    })
}

pub(crate) fn confirmation_body(pin: &RegistrationPin) -> GoConversionConfirmBody {
    GoConversionConfirmBody {
        same_subscription: false,
        preview_id: pin.preview_id.clone(),
        confirmation_id: pin.confirmation_id,
        kind: GoConversionKind::Fresh,
        account: pin.selector.account.clone(),
        expected: pin.expected.clone(),
    }
}

pub(crate) fn change_matches(change: &super::SettingChange, expected: &EvidenceBinding) -> bool {
    change.snippet_id.is_none()
        && change.schedule_id.is_none()
        && change.base_revision == expected.visible_revision
        && change.before == expected.basis["projection"]
        && change.after == registration_after(&change.before)
}

pub(crate) struct PreviewRuntime<'a> {
    pub(crate) registry: Option<&'a crate::session::Registry>,
    pub(crate) native_gate: bool,
    pub(crate) restore: Uuid,
}

pub(crate) async fn build_preview(
    conn: &mut PgConnection,
    owner: Uuid,
    selector: &GoRegistrationSelector,
    confirmation_id: Option<Uuid>,
    limits: &LimitsConfig,
    runtime: PreviewRuntime<'_>,
) -> Result<Option<(GoConversionPreviewView, SavedLifecycleFacts)>, sqlx::Error> {
    let saved = go_conversion::saved_lifecycle_in_tx(conn, owner, &selector.account).await?;
    let native_registry = runtime.registry.filter(|_| runtime.native_gate);
    let before = native_registry.map(|registry| {
        go_conversion::live_evidence_snapshot(
            registry,
            owner,
            runtime.restore,
            selector.polling_machine_id,
        )
    });
    let body = GoConversionPreviewBody {
        kind: GoConversionKind::Fresh,
        account: selector.account.clone(),
        polling_machine_id: selector.polling_machine_id,
        legacy_scopes: Vec::new(),
    };
    let preview = go_sources::fresh_preview_with_confirmation_in_tx(
        conn,
        owner,
        &body,
        confirmation_id,
        Utc::now(),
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
            owner,
            runtime.restore,
            selector.polling_machine_id,
        )
    });
    if go_conversion::validate_final_evidence(&view, before, after).is_err() {
        return Ok(None);
    }
    Ok(Some((view, saved)))
}

pub(crate) struct RegistrationEvidence {
    pub(crate) projection: Value,
    pub(crate) revision: i64,
    pub(crate) binding: EvidenceBinding,
}

pub(crate) async fn evidence_from_view(
    conn: &mut PgConnection,
    owner: Uuid,
    conversation: Uuid,
    selector: &GoRegistrationSelector,
    saved: SavedLifecycleFacts,
    restore: Uuid,
    view: &GoConversionPreviewView,
) -> Result<Option<RegistrationEvidence>, sqlx::Error> {
    if !ready(view) {
        return Ok(None);
    }
    let projection = projection_for(view, selector, saved);
    let revision = js_safe_revision(&projection);
    let mut basis = json!({
        "action": "register",
        "kind": "fresh",
        "target": {
            "account": selector.account,
            "polling_machine_id": selector.polling_machine_id,
        },
        "confirmation_id": view.confirmation_id,
        "preview_id": view.preview_id,
        "expected": view.expected,
        "saved_lifecycle": {
            "mode": saved.mode.as_str(),
            "polling_machine_id": saved.polling_machine_id,
        },
        "projection": projection,
        "revision": revision,
        "restore_generation": restore,
    });
    let keys = vec![
        role_dependency_key(conversation),
        machine_dependency_key(selector.polling_machine_id),
    ];
    settings_evidence::attach_dependencies(conn, &mut basis, &keys).await?;
    let binding = EvidenceBinding {
        kind: KIND.to_owned(),
        resource_id: Some(selector.polling_machine_id),
        projection_hash: settings_evidence::projection_hash(&projection, revision),
        visible_revision: revision,
        basis,
        access_fingerprint: access_fingerprint(owner),
    };
    Ok(Some(RegistrationEvidence {
        projection,
        revision,
        binding,
    }))
}

fn verify_view_binding(
    view: &GoConversionPreviewView,
    saved: SavedLifecycleFacts,
    selector: &GoRegistrationSelector,
    restore: Uuid,
    expected: &EvidenceBinding,
    owner: Uuid,
) -> Option<RegistrationPin> {
    if expected.kind != KIND
        || expected.resource_id != Some(selector.polling_machine_id)
        || expected.access_fingerprint != access_fingerprint(owner)
    {
        return None;
    }
    let pin = pin_from_basis(&expected.basis)?;
    if pin.selector != *selector
        || pin.restore_generation != restore
        || !ready(view)
        || view.confirmation_id != pin.confirmation_id
        || view.preview_id != pin.preview_id
        || view.expected != pin.expected
        || saved != pin.saved_lifecycle
    {
        return None;
    }
    let projection = projection_for(view, selector, saved);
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
    let Some((view, saved)) = build_preview(
        conn,
        caller.owner_id,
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

pub(super) async fn read_go_registration(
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
    if args.limit.is_some() || args.cursor.is_some() {
        return Err(invalid("limit and cursor are not used by go_registration"));
    }
    let Some(selector_args) = args.go_registration.as_ref() else {
        return Err(invalid(
            "go_registration needs a selector {kind:\"fresh\", account, polling_machine_id}",
        ));
    };
    let selector = parse_selector(selector_args)?;
    let role = current_role(conn, caller).await?;
    if !role.can_propose {
        return Err(ToolError::with_message(
            ToolErrorCode::ReadOnlySession,
            "go_registration is available only to a live root session with owner settings proposal authority",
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
            "go_registration polling_machine_id is not a known owner machine",
        ));
    }
    let native_gate = live.enabled && context.registry.schedule_release.go_native_execution();
    let Some((view, saved)) = build_preview(
        conn,
        caller.owner_id,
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
    let evidence = if ready(&view) {
        evidence_from_view(
            conn,
            caller.owner_id,
            caller.conversation_id,
            &selector,
            saved,
            restore,
            &view,
        )
        .await?
    } else {
        None
    };
    let now = observed_at(conn).await?;
    let observed = observed_wire(now);
    let (projection, revision) = match evidence.as_ref() {
        Some(evidence) => (evidence.projection.clone(), evidence.revision),
        None => {
            let projection = projection_for(&view, &selector, saved);
            let revision = js_safe_revision(&projection);
            (projection, revision)
        }
    };
    let complete = evidence.is_some();
    let mut answer = json!({
        "setting": SETTING_ID,
        "title": TITLE,
        "description": "Явная регистрация новой именованной пары Go по свежему прямому замеру",
        "family": "limits",
        "family_title": "Лимиты",
        "scope": "owner",
        "effect": "owner_decision",
        "actions": if complete { role.actions() } else { json!(["read"]) },
        "form_version": 1,
        "revision": revision,
        "source": "live",
        "observed_at": observed.clone(),
        "saved": projection.clone(),
        "effective": projection.clone(),
        "provenance": {
            "source": "live",
            "saved": false,
            "defaulted": false,
            "scope": "owner",
            "observed_at": observed,
            "basis": "go_registration_live",
            "default_name": null,
            "effective_basis": "owner_visible_fresh_registration",
        },
        "value": projection,
        "value_complete": complete,
        "selected": null,
        "next_cursor": null,
        "read_proof": null,
        "notice": "Только явная регистрация новой именованной пары по текущему замеру: без Авто, делегатов, нативной привязки, платной готовности и изменения маршрутов или очередей.",
    });
    let Some(evidence) = evidence else {
        return Ok(answer);
    };
    if wire_len(&answer)? + 96 > MAX_SETTINGS_PAGE_BYTES {
        settings_evidence::mark_read_incomplete(
            conn,
            caller,
            KIND,
            Some(selector.polling_machine_id),
        )
        .await?;
        answer["value_complete"] = json!(false);
        answer["actions"] = json!(["read"]);
        return Ok(answer);
    }
    let role_fingerprint = role.rights_fingerprint(caller.owner_id, caller.conversation_id);
    let proof =
        settings_evidence::issue_read_proof(conn, caller, &role_fingerprint, &evidence.binding)
            .await?;
    answer["read_proof"] = json!(proof);
    Ok(answer)
}
