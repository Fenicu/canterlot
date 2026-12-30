//! Явное подтверждение одной нативной пары Go владельцем через карточку настройки.
//! Чтение и предложение принимают только безопасные идентификаторы из `go_profiles`;
//! точная ревизия решения остаётся приватным доказательством на хабе.

use canterlot_proto::limits::valid_account;
use chrono::SecondsFormat;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::*;
use crate::go_native_approval::ApprovalError;
use crate::go_native_approval::owner::{
    self, GoNativePairAction as OwnerAction, LivePairStatus, OwnerNativePairSnapshot,
};

pub(crate) const SETTING_ID: &str = "go_native_pair";
pub(crate) const KIND: &str = "go_native_pair";

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GoPairSelectorArgs {
    pub(crate) machine_id: String,
    pub(crate) harness: String,
    pub(crate) profile: String,
    pub(crate) usage_source: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GoPairSelector {
    pub(crate) machine_id: Uuid,
    pub(crate) harness: String,
    pub(crate) profile: String,
    pub(crate) usage_source: String,
}

impl GoPairSelector {
    fn valid(&self) -> bool {
        !self.machine_id.is_nil()
            && matches!(self.harness.as_str(), "opencode" | "pi")
            && valid_account(&self.profile)
            && valid_account(&self.usage_source)
    }
}

pub(crate) fn parse_selector(args: &GoPairSelectorArgs) -> Result<GoPairSelector, ToolError> {
    let machine_id = Uuid::parse_str(&args.machine_id)
        .map_err(|_| invalid("go_pair.machine_id must be a UUID from go_profiles"))?;
    let selector = GoPairSelector {
        machine_id,
        harness: args.harness.clone(),
        profile: args.profile.clone(),
        usage_source: args.usage_source.clone(),
    };
    if !selector.valid() {
        return Err(invalid(
            "go_pair must name machine_id, harness (opencode or pi), profile and usage_source from go_profiles",
        ));
    }
    Ok(selector)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GoPairAction {
    Grant,
    Revoke,
    GrantOwnerAuto,
    RevokeOwnerAuto,
    GrantDelegateAuto,
    RevokeDelegateAuto,
}

impl GoPairAction {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw {
            "grant" => Some(Self::Grant),
            "revoke" => Some(Self::Revoke),
            "grant_owner_auto" => Some(Self::GrantOwnerAuto),
            "revoke_owner_auto" => Some(Self::RevokeOwnerAuto),
            "grant_delegate_auto" => Some(Self::GrantDelegateAuto),
            "revoke_delegate_auto" => Some(Self::RevokeDelegateAuto),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Grant => "grant",
            Self::Revoke => "revoke",
            Self::GrantOwnerAuto => "grant_owner_auto",
            Self::RevokeOwnerAuto => "revoke_owner_auto",
            Self::GrantDelegateAuto => "grant_delegate_auto",
            Self::RevokeDelegateAuto => "revoke_delegate_auto",
        }
    }

    pub(crate) fn enabling(self) -> bool {
        matches!(
            self,
            Self::Grant | Self::GrantOwnerAuto | Self::GrantDelegateAuto
        )
    }

    pub(crate) fn owner_action(self) -> OwnerAction {
        match self {
            Self::Grant => OwnerAction::Grant,
            Self::Revoke => OwnerAction::Revoke,
            Self::GrantOwnerAuto => OwnerAction::GrantOwnerAuto,
            Self::RevokeOwnerAuto => OwnerAction::RevokeOwnerAuto,
            Self::GrantDelegateAuto => OwnerAction::GrantDelegateAuto,
            Self::RevokeDelegateAuto => OwnerAction::RevokeDelegateAuto,
        }
    }

    fn no_op(self, snapshot: &OwnerNativePairSnapshot) -> bool {
        match self {
            Self::Grant => snapshot.delegates_allowed,
            Self::Revoke => !snapshot.delegates_allowed,
            Self::GrantOwnerAuto => snapshot.owner_auto_allowed,
            Self::RevokeOwnerAuto => !snapshot.owner_auto_allowed,
            Self::GrantDelegateAuto => snapshot.delegate_auto_allowed,
            Self::RevokeDelegateAuto => !snapshot.delegate_auto_allowed,
        }
    }
}

#[derive(Clone)]
pub(crate) struct GoPairActionPin {
    pub(crate) selector: GoPairSelector,
    pub(crate) restore_generation: Uuid,
    pub(crate) action: GoPairAction,
    generation: i64,
    account_revision: i64,
    source_profile_id: Uuid,
    source_binding_revision: Uuid,
    native_profile_id: Uuid,
    native_revision: Uuid,
    saved_revision: String,
    approved: bool,
    delegates_allowed: bool,
    owner_auto_allowed: bool,
    delegate_auto_allowed: bool,
    delegation_revision: i64,
    auto_revision: i64,
    live_revision: Option<String>,
}

#[derive(Clone, Copy)]
pub(crate) struct NativePairRuntime<'a> {
    pub(crate) registry: Option<&'a crate::session::Registry>,
    pub(crate) gate_enabled: bool,
    pub(crate) direct_poll: bool,
    pub(crate) restore_generation: Option<Uuid>,
}

impl<'a> NativePairRuntime<'a> {
    pub(crate) const fn unavailable() -> Self {
        Self {
            registry: None,
            gate_enabled: false,
            direct_poll: false,
            restore_generation: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GoPairPin {
    pub(crate) selector: GoPairSelector,
    pub(crate) generation: i64,
    pub(crate) account_revision: i64,
    pub(crate) source_profile_id: Uuid,
    pub(crate) source_binding_revision: Uuid,
    pub(crate) native_profile_id: Uuid,
    pub(crate) native_revision: Uuid,
    pub(crate) live_revision: String,
    pub(crate) restore_generation: Uuid,
}

pub(crate) struct NativePairEvidence {
    pub(crate) projection: Value,
    pub(crate) revision: i64,
    pub(crate) binding: EvidenceBinding,
}

pub(crate) fn capability_missing() -> ToolError {
    ToolError::with_message(
        ToolErrorCode::CapabilityMissing,
        "go_native_pair is unavailable",
    )
}

pub(crate) fn not_confirmable() -> ToolError {
    invalid("go_native_pair_not_confirmable")
}

fn approval_db(error: ApprovalError) -> sqlx::Error {
    match error {
        ApprovalError::Db(error) => error,
    }
}

pub(crate) async fn current_restore_generation(
    conn: &mut PgConnection,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar("select restore_generation from installation")
        .fetch_optional(&mut *conn)
        .await
}

pub(crate) async fn snapshot_in_tx(
    conn: &mut PgConnection,
    registry: &crate::session::Registry,
    owner: Uuid,
    restore: Uuid,
    limits: &LimitsConfig,
    selector: &GoPairSelector,
) -> Result<Option<OwnerNativePairSnapshot>, sqlx::Error> {
    let selector = owner::NativePairSelector {
        machine_id: selector.machine_id,
        harness: &selector.harness,
        profile: &selector.profile,
        usage_source: &selector.usage_source,
    };
    owner::owner_native_pair_in_tx(conn, registry, owner, restore, limits, &selector)
        .await
        .map_err(approval_db)
}

pub(crate) fn confirmable(snapshot: &OwnerNativePairSnapshot) -> bool {
    !snapshot.approved
        && !snapshot.delegates_allowed
        && !snapshot.owner_auto_allowed
        && !snapshot.delegate_auto_allowed
        && snapshot.delegation_revision == 0
        && snapshot.auto_revision == 0
        && snapshot.live == LivePairStatus::Available
        && snapshot
            .live_revision
            .as_deref()
            .is_some_and(|value| !value.is_empty())
}

fn projection(snapshot: &OwnerNativePairSnapshot) -> Value {
    json!({
        "linked": false,
        "machine_id": snapshot.machine_id,
        "machine_name": super::go_profiles::safe_name(&snapshot.machine_name),
        "harness": snapshot.harness,
        "profile": snapshot.profile,
        "usage_source": snapshot.usage_source,
        "owner_chats": false,
        "delegates_allowed": false,
        "owner_auto_allowed": false,
        "delegate_auto_allowed": false,
        "affected": {
            "conversations": "unchanged",
            "routes": "unchanged",
            "pending_work": "unchanged",
            "schedules": "unchanged"
        },
        "paid_readiness": "not_established"
    })
}

pub(crate) fn after_projection(before: &Value) -> Value {
    let mut after = before.clone();
    if let Some(object) = after.as_object_mut() {
        object.insert("linked".to_owned(), json!(true));
        object.insert("owner_chats".to_owned(), json!(true));
    }
    after
}

pub(crate) fn access_fingerprint(owner: Uuid) -> String {
    settings_evidence::access_hash(json!({"owner": owner, "kind": KIND}))
}

pub(crate) fn action_from_basis(basis: &Value) -> Result<Option<GoPairAction>, ()> {
    let object = basis.as_object().ok_or(())?;
    match object.get("action") {
        None => Ok(None),
        Some(value) => value
            .as_str()
            .and_then(GoPairAction::parse)
            .map(Some)
            .ok_or(()),
    }
}

pub(crate) fn action_pin_from_basis(basis: &Value) -> Option<GoPairActionPin> {
    let object = basis.as_object()?;
    let action = object
        .get("action")?
        .as_str()
        .and_then(GoPairAction::parse)?;
    let target = object.get("target")?.as_object()?;
    let selector = GoPairSelector {
        machine_id: parse_uuid(target.get("machine_id"))?,
        harness: target.get("harness")?.as_str()?.to_owned(),
        profile: target.get("profile")?.as_str()?.to_owned(),
        usage_source: target.get("usage_source")?.as_str()?.to_owned(),
    };
    if !selector.valid() {
        return None;
    }
    let generation = target.get("generation")?.as_i64()?;
    let account_revision = target.get("account_revision")?.as_i64()?;
    if generation <= 0 || account_revision <= 0 {
        return None;
    }
    let source_profile_id = parse_uuid(target.get("source_profile_id"))?;
    let source_binding_revision = parse_uuid(target.get("source_binding_revision"))?;
    let native_profile_id = parse_uuid(target.get("native_profile_id"))?;
    let native_revision = parse_uuid(target.get("native_revision"))?;
    if [
        source_profile_id,
        source_binding_revision,
        native_profile_id,
        native_revision,
    ]
    .iter()
    .any(|id| id.is_nil())
    {
        return None;
    }
    let saved_revision = object.get("saved_revision")?.as_str()?.to_owned();
    if saved_revision.is_empty() {
        return None;
    }
    let flags = object.get("flags")?.as_object()?;
    let approved = flags.get("approved")?.as_bool()?;
    let delegates_allowed = flags.get("delegates_allowed")?.as_bool()?;
    let owner_auto_allowed = flags.get("owner_auto_allowed")?.as_bool()?;
    let delegate_auto_allowed = flags.get("delegate_auto_allowed")?.as_bool()?;
    let delegation_revision = object.get("delegation_revision")?.as_i64()?;
    let auto_revision = object.get("auto_revision")?.as_i64()?;
    if delegation_revision < 0 || auto_revision < 0 {
        return None;
    }
    let restore_generation = parse_uuid(object.get("restore_generation"))?;
    if restore_generation.is_nil() {
        return None;
    }
    let live_revision = if action.enabling() {
        let live = target.get("live_revision")?.as_str()?.to_owned();
        if live.is_empty() {
            return None;
        }
        Some(live)
    } else {
        None
    };
    Some(GoPairActionPin {
        selector,
        restore_generation,
        action,
        generation,
        account_revision,
        source_profile_id,
        source_binding_revision,
        native_profile_id,
        native_revision,
        saved_revision,
        approved,
        delegates_allowed,
        owner_auto_allowed,
        delegate_auto_allowed,
        delegation_revision,
        auto_revision,
        live_revision,
    })
}

fn pin_action_basis(
    snapshot: &OwnerNativePairSnapshot,
    projection: &Value,
    revision: i64,
    restore_generation: Uuid,
    action: GoPairAction,
) -> Option<Value> {
    if !action_is_possible(snapshot, action) || snapshot.saved_revision.is_empty() {
        return None;
    }
    let selector = GoPairSelector {
        machine_id: snapshot.machine_id,
        harness: snapshot.harness.clone(),
        profile: snapshot.profile.clone(),
        usage_source: snapshot.usage_source.clone(),
    };
    if !selector.valid() || restore_generation.is_nil() {
        return None;
    }
    let live_revision = if action.enabling() {
        let live = snapshot.live_revision.clone()?;
        if live.is_empty() {
            return None;
        }
        Some(live)
    } else {
        None
    };
    let mut target = json!({
        "machine_id": selector.machine_id,
        "harness": selector.harness,
        "profile": selector.profile,
        "usage_source": selector.usage_source,
        "generation": snapshot.generation,
        "account_revision": snapshot.account_revision,
        "source_profile_id": snapshot.source_profile_id,
        "source_binding_revision": snapshot.source_binding_revision,
        "native_profile_id": snapshot.native_profile_id,
        "native_revision": snapshot.native_revision,
    });
    if let Some(live) = live_revision {
        target["live_revision"] = json!(live);
    }
    Some(json!({
        "target": target,
        "restore_generation": restore_generation,
        "projection": projection,
        "revision": revision,
        "action": action.as_str(),
        "saved_revision": snapshot.saved_revision,
        "flags": {
            "approved": snapshot.approved,
            "delegates_allowed": snapshot.delegates_allowed,
            "owner_auto_allowed": snapshot.owner_auto_allowed,
            "delegate_auto_allowed": snapshot.delegate_auto_allowed,
        },
        "delegation_revision": snapshot.delegation_revision,
        "auto_revision": snapshot.auto_revision,
    }))
}

fn snapshot_matches_action_pin(snapshot: &OwnerNativePairSnapshot, pin: &GoPairActionPin) -> bool {
    snapshot.machine_id == pin.selector.machine_id
        && snapshot.harness == pin.selector.harness
        && snapshot.profile == pin.selector.profile
        && snapshot.usage_source == pin.selector.usage_source
        && snapshot.generation == pin.generation
        && snapshot.account_revision == pin.account_revision
        && snapshot.source_profile_id == pin.source_profile_id
        && snapshot.source_binding_revision == pin.source_binding_revision
        && snapshot.native_profile_id == pin.native_profile_id
        && snapshot.native_revision == pin.native_revision
        && snapshot.restore_generation == pin.restore_generation
        && snapshot.saved_revision == pin.saved_revision
        && snapshot.approval_id.is_some()
        && snapshot.approved == pin.approved
        && snapshot.delegates_allowed == pin.delegates_allowed
        && snapshot.owner_auto_allowed == pin.owner_auto_allowed
        && snapshot.delegate_auto_allowed == pin.delegate_auto_allowed
        && snapshot.delegation_revision == pin.delegation_revision
        && snapshot.auto_revision == pin.auto_revision
        && if pin.action.enabling() {
            snapshot.live == LivePairStatus::Available
                && snapshot.live_revision.as_deref() == pin.live_revision.as_deref()
        } else {
            true
        }
}

fn action_is_possible(snapshot: &OwnerNativePairSnapshot, action: GoPairAction) -> bool {
    snapshot.approved
        && snapshot.approval_id.is_some()
        && !snapshot.saved_revision.is_empty()
        && !action.no_op(snapshot)
        && if action.enabling() {
            snapshot.live == LivePairStatus::Available
                && snapshot
                    .live_revision
                    .as_deref()
                    .is_some_and(|value| !value.is_empty())
        } else {
            true
        }
}

fn effect_json(
    approved: bool,
    delegates_allowed: bool,
    owner_auto_allowed: bool,
    delegate_auto_allowed: bool,
) -> Value {
    json!({
        "owner_chats": if approved { "linked" } else { "unlinked" },
        "delegate_chats": if delegates_allowed { "allowed" } else { "blocked" },
        "owner_auto": if owner_auto_allowed { "enabled" } else { "disabled" },
        "delegate_auto": if delegate_auto_allowed { "enabled" } else { "disabled" },
        "delegate_auto_without_delegate_access": delegate_auto_allowed && !delegates_allowed,
        "paid_readiness": "not_established",
    })
}

fn live_status_json(live: LivePairStatus) -> Value {
    match live {
        LivePairStatus::Available => {
            json!({"known": true, "preview_available": true, "reason": null})
        }
        LivePairStatus::Unavailable(reason) => {
            json!({"known": true, "preview_available": false, "reason": reason})
        }
        LivePairStatus::Unknown(reason) => {
            json!({"known": false, "preview_available": null, "reason": reason})
        }
    }
}

fn projection_for_action(
    snapshot: &OwnerNativePairSnapshot,
    action: GoPairAction,
) -> Option<Value> {
    if !action_is_possible(snapshot, action) {
        return None;
    }
    let selector = GoPairSelector {
        machine_id: snapshot.machine_id,
        harness: snapshot.harness.clone(),
        profile: snapshot.profile.clone(),
        usage_source: snapshot.usage_source.clone(),
    };
    selector.valid().then(|| {
        json!({
            "action": action.as_str(),
            "linked": true,
            "machine_id": snapshot.machine_id,
            "machine_name": super::go_profiles::safe_name(&snapshot.machine_name),
            "harness": snapshot.harness,
            "profile": snapshot.profile,
            "usage_source": snapshot.usage_source,
            "generation": snapshot.generation,
            "account_revision": snapshot.account_revision,
            "owner_chats": true,
            "delegates_allowed": snapshot.delegates_allowed,
            "owner_auto_allowed": snapshot.owner_auto_allowed,
            "delegate_auto_allowed": snapshot.delegate_auto_allowed,
            "delegation_revision": snapshot.delegation_revision,
            "auto_revision": snapshot.auto_revision,
            "affected": {
                "conversations": "unchanged",
                "routes": "unchanged",
                "pending_work": "unchanged",
                "schedules": "unchanged",
            },
            "effect": effect_json(
                true,
                snapshot.delegates_allowed,
                snapshot.owner_auto_allowed,
                snapshot.delegate_auto_allowed,
            ),
            "paid_readiness": "not_established",
        })
    })
}

pub(crate) fn after_projection_for_action(before: &Value, action: GoPairAction) -> Option<Value> {
    if before.get("action").and_then(Value::as_str) != Some(action.as_str()) {
        return None;
    }
    let delegates_allowed = before.get("delegates_allowed")?.as_bool()?;
    let owner_auto_allowed = before.get("owner_auto_allowed")?.as_bool()?;
    let delegate_auto_allowed = before.get("delegate_auto_allowed")?.as_bool()?;
    let mut delegation_revision = before.get("delegation_revision")?.as_i64()?;
    let mut auto_revision = before.get("auto_revision")?.as_i64()?;
    let (delegates_allowed, owner_auto_allowed, delegate_auto_allowed) = match action {
        GoPairAction::Grant if !delegates_allowed => {
            delegation_revision += 1;
            (true, owner_auto_allowed, delegate_auto_allowed)
        }
        GoPairAction::Revoke if delegates_allowed => {
            delegation_revision += 1;
            (false, owner_auto_allowed, delegate_auto_allowed)
        }
        GoPairAction::GrantOwnerAuto if !owner_auto_allowed => {
            auto_revision += 1;
            (delegates_allowed, true, delegate_auto_allowed)
        }
        GoPairAction::RevokeOwnerAuto if owner_auto_allowed => {
            auto_revision += 1;
            (delegates_allowed, false, delegate_auto_allowed)
        }
        GoPairAction::GrantDelegateAuto if !delegate_auto_allowed => {
            auto_revision += 1;
            (delegates_allowed, owner_auto_allowed, true)
        }
        GoPairAction::RevokeDelegateAuto if delegate_auto_allowed => {
            auto_revision += 1;
            (delegates_allowed, owner_auto_allowed, false)
        }
        _ => return None,
    };
    let mut after = before.clone();
    let object = after.as_object_mut()?;
    object.insert("delegates_allowed".to_owned(), json!(delegates_allowed));
    object.insert("owner_auto_allowed".to_owned(), json!(owner_auto_allowed));
    object.insert(
        "delegate_auto_allowed".to_owned(),
        json!(delegate_auto_allowed),
    );
    object.insert("delegation_revision".to_owned(), json!(delegation_revision));
    object.insert("auto_revision".to_owned(), json!(auto_revision));
    object.insert(
        "effect".to_owned(),
        effect_json(
            true,
            delegates_allowed,
            owner_auto_allowed,
            delegate_auto_allowed,
        ),
    );
    Some(after)
}

fn effective_action_projection(snapshot: &OwnerNativePairSnapshot, action: GoPairAction) -> Value {
    json!({
        "action": action.as_str(),
        "linked": snapshot.approved,
        "owner_chats": snapshot.approved,
        "delegates_allowed": snapshot.delegates_allowed,
        "owner_auto_allowed": snapshot.owner_auto_allowed,
        "delegate_auto_allowed": snapshot.delegate_auto_allowed,
        "delegate_auto_without_delegate_access": snapshot.delegate_auto_allowed && !snapshot.delegates_allowed,
        "live": live_status_json(snapshot.live),
        "paid_readiness": "not_established",
    })
}

pub(crate) async fn action_evidence_from_snapshot(
    conn: &mut PgConnection,
    owner: Uuid,
    conversation: Uuid,
    restore_generation: Uuid,
    snapshot: &OwnerNativePairSnapshot,
    action: GoPairAction,
) -> Result<Option<NativePairEvidence>, sqlx::Error> {
    let Some(projection) = projection_for_action(snapshot, action) else {
        return Ok(None);
    };
    let revision = js_safe_revision(&projection);
    let Some(mut basis) =
        pin_action_basis(snapshot, &projection, revision, restore_generation, action)
    else {
        return Ok(None);
    };
    let keys = vec![
        role_dependency_key(conversation),
        machine_dependency_key(snapshot.machine_id),
    ];
    settings_evidence::attach_dependencies(conn, &mut basis, &keys).await?;
    let projection_hash = settings_evidence::projection_hash(&projection, revision);
    let binding = EvidenceBinding {
        kind: KIND.to_owned(),
        resource_id: Some(snapshot.machine_id),
        projection_hash,
        visible_revision: revision,
        basis,
        access_fingerprint: access_fingerprint(owner),
    };
    Ok(Some(NativePairEvidence {
        projection,
        revision,
        binding,
    }))
}

pub(crate) fn verify_action_binding(
    snapshot: &OwnerNativePairSnapshot,
    expected: &EvidenceBinding,
    owner: Uuid,
    action: GoPairAction,
) -> bool {
    if expected.kind != KIND
        || expected.resource_id != Some(snapshot.machine_id)
        || expected.access_fingerprint != access_fingerprint(owner)
    {
        return false;
    }
    let Some(pin) = action_pin_from_basis(&expected.basis) else {
        return false;
    };
    if pin.action != action
        || !snapshot_matches_action_pin(snapshot, &pin)
        || !action_is_possible(snapshot, action)
    {
        return false;
    }
    let Some(projection) = projection_for_action(snapshot, action) else {
        return false;
    };
    let revision = js_safe_revision(&projection);
    revision == expected.visible_revision
        && settings_evidence::projection_hash(&projection, revision) == expected.projection_hash
        && expected.basis["projection"] == projection
}

pub(crate) fn action_decision_revision(
    snapshot: &OwnerNativePairSnapshot,
    action: GoPairAction,
) -> Option<String> {
    if action.enabling() {
        snapshot
            .live_revision
            .clone()
            .filter(|revision| !revision.is_empty())
    } else {
        (!snapshot.saved_revision.is_empty()).then(|| snapshot.saved_revision.clone())
    }
}

pub(crate) fn ensure_action_available(
    snapshot: &OwnerNativePairSnapshot,
    action: GoPairAction,
) -> Result<(), ToolError> {
    if !snapshot.approved || snapshot.approval_id.is_none() || snapshot.saved_revision.is_empty() {
        return Err(invalid("go_native_pair_action_unsupported"));
    }
    if action.no_op(snapshot) {
        return Err(invalid("go_native_pair_action_noop"));
    }
    if action.enabling()
        && (snapshot.live != LivePairStatus::Available
            || !snapshot
                .live_revision
                .as_deref()
                .is_some_and(|value| !value.is_empty()))
    {
        return Err(invalid("go_native_pair_action_unavailable"));
    }
    Ok(())
}

fn action_notice(action: GoPairAction) -> &'static str {
    match action {
        GoPairAction::Grant => {
            "Делегатам будет разрешён ручной выбор этой пары; Авто не включается, для платных ходов нужен свежий именованный замер."
        }
        GoPairAction::Revoke => {
            "Доступ делегатов к этой паре будет запрещён; ваши чаты и сохранённая связь сохранятся."
        }
        GoPairAction::GrantOwnerAuto => {
            "Авто для ваших чатов будет включено; ручной доступ и доступ делегатов не меняются, для платных ходов нужен свежий замер."
        }
        GoPairAction::RevokeOwnerAuto => {
            "Авто для ваших чатов будет отключено; ручной доступ сохранится."
        }
        GoPairAction::GrantDelegateAuto => {
            "Авто для делегатов будет включено; без разрешения делегатам и свежего замера запуск недоступен."
        }
        GoPairAction::RevokeDelegateAuto => {
            "Авто для делегатов будет отключено; ручной доступ не изменится."
        }
    }
}

fn pin_from_snapshot(
    snapshot: &OwnerNativePairSnapshot,
    restore_generation: Uuid,
) -> Option<GoPairPin> {
    let live_revision = snapshot.live_revision.clone()?;
    if live_revision.is_empty() {
        return None;
    }
    let selector = GoPairSelector {
        machine_id: snapshot.machine_id,
        harness: snapshot.harness.clone(),
        profile: snapshot.profile.clone(),
        usage_source: snapshot.usage_source.clone(),
    };
    selector.valid().then_some(GoPairPin {
        selector,
        generation: snapshot.generation,
        account_revision: snapshot.account_revision,
        source_profile_id: snapshot.source_profile_id,
        source_binding_revision: snapshot.source_binding_revision,
        native_profile_id: snapshot.native_profile_id,
        native_revision: snapshot.native_revision,
        live_revision,
        restore_generation,
    })
}

fn parse_uuid(value: Option<&Value>) -> Option<Uuid> {
    Uuid::parse_str(value?.as_str()?).ok()
}

pub(crate) fn pin_from_basis(basis: &Value) -> Option<GoPairPin> {
    let object = basis.as_object()?;
    let target = object.get("target")?.as_object()?;
    let selector = GoPairSelector {
        machine_id: parse_uuid(target.get("machine_id"))?,
        harness: target.get("harness")?.as_str()?.to_owned(),
        profile: target.get("profile")?.as_str()?.to_owned(),
        usage_source: target.get("usage_source")?.as_str()?.to_owned(),
    };
    if !selector.valid() {
        return None;
    }
    let generation = target.get("generation")?.as_i64()?;
    let account_revision = target.get("account_revision")?.as_i64()?;
    let live_revision = target.get("live_revision")?.as_str()?.to_owned();
    let restore_generation = parse_uuid(object.get("restore_generation"))?;
    if generation <= 0
        || account_revision <= 0
        || live_revision.is_empty()
        || restore_generation.is_nil()
    {
        return None;
    }
    Some(GoPairPin {
        selector,
        generation,
        account_revision,
        source_profile_id: parse_uuid(target.get("source_profile_id"))?,
        source_binding_revision: parse_uuid(target.get("source_binding_revision"))?,
        native_profile_id: parse_uuid(target.get("native_profile_id"))?,
        native_revision: parse_uuid(target.get("native_revision"))?,
        live_revision,
        restore_generation,
    })
}

pub(crate) fn pin_basis(
    snapshot: &OwnerNativePairSnapshot,
    projection: &Value,
    revision: i64,
    restore_generation: Uuid,
) -> Option<Value> {
    let pin = pin_from_snapshot(snapshot, restore_generation)?;
    Some(json!({
        "target": {
            "machine_id": pin.selector.machine_id,
            "harness": pin.selector.harness,
            "profile": pin.selector.profile,
            "usage_source": pin.selector.usage_source,
            "generation": pin.generation,
            "account_revision": pin.account_revision,
            "source_profile_id": pin.source_profile_id,
            "source_binding_revision": pin.source_binding_revision,
            "native_profile_id": pin.native_profile_id,
            "native_revision": pin.native_revision,
            "live_revision": pin.live_revision,
        },
        "restore_generation": pin.restore_generation,
        "projection": projection,
        "revision": revision,
    }))
}

fn snapshot_matches_pin(snapshot: &OwnerNativePairSnapshot, pin: &GoPairPin) -> bool {
    snapshot.machine_id == pin.selector.machine_id
        && snapshot.harness == pin.selector.harness
        && snapshot.profile == pin.selector.profile
        && snapshot.usage_source == pin.selector.usage_source
        && snapshot.generation == pin.generation
        && snapshot.account_revision == pin.account_revision
        && snapshot.source_profile_id == pin.source_profile_id
        && snapshot.source_binding_revision == pin.source_binding_revision
        && snapshot.native_profile_id == pin.native_profile_id
        && snapshot.native_revision == pin.native_revision
        && snapshot.live_revision.as_deref() == Some(pin.live_revision.as_str())
}

pub(crate) fn verify_snapshot_binding(
    snapshot: &OwnerNativePairSnapshot,
    expected: &EvidenceBinding,
    owner: Uuid,
) -> bool {
    if expected.kind != KIND
        || expected.resource_id != Some(snapshot.machine_id)
        || expected.access_fingerprint != access_fingerprint(owner)
    {
        return false;
    }
    let Some(pin) = pin_from_basis(&expected.basis) else {
        return false;
    };
    if !snapshot_matches_pin(snapshot, &pin) || !confirmable(snapshot) {
        return false;
    }
    let projection = projection(snapshot);
    let revision = js_safe_revision(&projection);
    revision == expected.visible_revision
        && settings_evidence::projection_hash(&projection, revision) == expected.projection_hash
        && expected.basis["projection"] == projection
}

pub(crate) async fn evidence_from_snapshot(
    conn: &mut PgConnection,
    owner: Uuid,
    conversation: Uuid,
    restore_generation: Uuid,
    snapshot: &OwnerNativePairSnapshot,
) -> Result<Option<NativePairEvidence>, sqlx::Error> {
    if !confirmable(snapshot) {
        return Ok(None);
    }
    let projection = projection(snapshot);
    let revision = js_safe_revision(&projection);
    let Some(mut basis) = pin_basis(snapshot, &projection, revision, restore_generation) else {
        return Ok(None);
    };
    let keys = vec![
        role_dependency_key(conversation),
        machine_dependency_key(snapshot.machine_id),
    ];
    settings_evidence::attach_dependencies(conn, &mut basis, &keys).await?;
    let projection_hash = settings_evidence::projection_hash(&projection, revision);
    let binding = EvidenceBinding {
        kind: KIND.to_owned(),
        resource_id: Some(snapshot.machine_id),
        projection_hash,
        visible_revision: revision,
        basis,
        access_fingerprint: access_fingerprint(owner),
    };
    Ok(Some(NativePairEvidence {
        projection,
        revision,
        binding,
    }))
}

pub(crate) async fn revalidate(
    conn: &mut PgConnection,
    caller: &Caller,
    role: &RoleProjection,
    expected: &EvidenceBinding,
    runtime: NativePairRuntime<'_>,
    limits: &LimitsConfig,
) -> Result<bool, sqlx::Error> {
    if expected.kind != KIND || !role.can_propose {
        return Ok(false);
    }
    let Some(registry) = runtime.registry else {
        return Ok(false);
    };
    if !runtime.gate_enabled || !registry.schedule_release.go_native_execution() {
        return Ok(false);
    }
    let action = match action_from_basis(&expected.basis) {
        Ok(action) => action,
        Err(()) => return Ok(false),
    };
    let (selector, pin_restore) = if action.is_some() {
        let Some(pin) = action_pin_from_basis(&expected.basis) else {
            return Ok(false);
        };
        (pin.selector, pin.restore_generation)
    } else {
        let Some(pin) = pin_from_basis(&expected.basis) else {
            return Ok(false);
        };
        (pin.selector, pin.restore_generation)
    };
    let db_restore = match restore_generation(conn).await {
        Ok(value) => value,
        Err(sqlx::Error::RowNotFound) => return Ok(false),
        Err(error) => return Err(error),
    };
    if db_restore != pin_restore {
        return Ok(false);
    }
    if runtime
        .restore_generation
        .is_some_and(|restore| restore != db_restore)
    {
        return Ok(false);
    }
    let Some(snapshot) = snapshot_in_tx(
        conn,
        registry,
        caller.owner_id,
        db_restore,
        limits,
        &selector,
    )
    .await?
    else {
        return Ok(false);
    };
    let verified = match action {
        Some(action) => verify_action_binding(&snapshot, expected, caller.owner_id, action),
        None => verify_snapshot_binding(&snapshot, expected, caller.owner_id),
    };
    if !verified {
        return Ok(false);
    }
    settings_evidence::dependencies_live_match(conn, &expected.basis).await
}

fn observed_wire(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(super) async fn read_go_native_pair(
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
    if args.limit.is_some() || args.cursor.is_some() {
        return Err(invalid("limit and cursor are not used by go_native_pair"));
    }
    let Some(target) = args.go_pair.as_ref() else {
        return Err(invalid(
            "go_pair is required for the go_native_pair setting",
        ));
    };
    let selector = parse_selector(target)?;
    let role = current_role(conn, caller).await?;
    if !role.can_propose {
        return Err(ToolError::with_message(
            ToolErrorCode::ReadOnlySession,
            "go_native_pair is available only to a live root session with owner settings proposal authority",
        ));
    }
    let Some(live) = go_live else {
        return Err(capability_missing());
    };
    if !live.enabled || !context.registry.schedule_release.go_native_execution() {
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
    let Some(snapshot) = snapshot_in_tx(
        conn,
        &context.registry,
        caller.owner_id,
        restore,
        context.limits.as_ref(),
        &selector,
    )
    .await?
    else {
        return Err(not_found());
    };
    if let Some(action) = args.go_action {
        ensure_action_available(&snapshot, action)?;
        let Some(evidence) = action_evidence_from_snapshot(
            conn,
            caller.owner_id,
            caller.conversation_id,
            restore,
            &snapshot,
            action,
        )
        .await?
        else {
            return Err(invalid("go_native_pair_action_unsupported"));
        };
        let now = observed_at(conn).await?;
        let observed = observed_wire(now);
        let saved = evidence.projection.clone();
        let effective = effective_action_projection(&snapshot, action);
        let mut answer = json!({
            "setting": SETTING_ID,
            "title": "Связка профиля Go",
            "description": "Явное изменение разрешения одного нативного профиля Go для владельца",
            "family": "limits",
            "family_title": "Лимиты",
            "scope": "owner",
            "effect": "owner_decision",
            "actions": role.actions(),
            "form_version": 1,
            "revision": evidence.revision,
            "source": "live",
            "observed_at": observed.clone(),
            "saved": saved.clone(),
            "effective": effective,
            "provenance": {
                "source": "live",
                "saved": true,
                "defaulted": false,
                "scope": "owner",
                "observed_at": observed,
                "basis": "go_native_pair_action",
                "default_name": null,
                "effective_basis": "owner_visible_action_projection",
            },
            "value": evidence.projection,
            "value_complete": true,
            "selected": null,
            "next_cursor": null,
            "read_proof": null,
            "notice": action_notice(action),
        });
        if wire_len(&answer)? + 96 > MAX_SETTINGS_PAGE_BYTES {
            settings_evidence::mark_read_incomplete(conn, caller, KIND, Some(selector.machine_id))
                .await?;
            answer["value_complete"] = json!(false);
            return Ok(answer);
        }
        let role_fingerprint = role.rights_fingerprint(caller.owner_id, caller.conversation_id);
        let proof =
            settings_evidence::issue_read_proof(conn, caller, &role_fingerprint, &evidence.binding)
                .await?;
        answer["read_proof"] = json!(proof);
        return Ok(answer);
    }
    let Some(evidence) = evidence_from_snapshot(
        conn,
        caller.owner_id,
        caller.conversation_id,
        restore,
        &snapshot,
    )
    .await?
    else {
        return Err(not_confirmable());
    };
    let now = observed_at(conn).await?;
    let observed = observed_wire(now);
    let mut answer = json!({
        "setting": SETTING_ID,
        "title": "Связка профиля Go",
        "description": "Явное подтверждение связи одного нативного профиля Go с источником для чатов владельца",
        "family": "limits",
        "family_title": "Лимиты",
        "scope": "owner",
        "effect": "owner_decision",
        "actions": role.actions(),
        "form_version": 1,
        "revision": evidence.revision,
        "source": "live",
        "observed_at": observed.clone(),
        "saved": null,
        "effective": null,
        "provenance": {
            "source": "live",
            "saved": false,
            "defaulted": false,
            "scope": "owner",
            "observed_at": observed,
            "basis": "go_native_pair_live",
            "default_name": null,
            "effective_basis": "owner_visible_confirmable_pair",
        },
        "value": evidence.projection,
        "value_complete": true,
        "selected": null,
        "next_cursor": null,
        "read_proof": null,
        "notice": "Только явное подтверждение этой пары для чатов владельца: Авто и делегаты не разрешаются, для платных ходов по-прежнему нужен свежий именованный замер.",
    });
    if wire_len(&answer)? + 96 > MAX_SETTINGS_PAGE_BYTES {
        settings_evidence::mark_read_incomplete(conn, caller, KIND, Some(selector.machine_id))
            .await?;
        answer["value_complete"] = json!(false);
        return Ok(answer);
    }
    let role_fingerprint = role.rights_fingerprint(caller.owner_id, caller.conversation_id);
    let proof =
        settings_evidence::issue_read_proof(conn, caller, &role_fingerprint, &evidence.binding)
            .await?;
    answer["read_proof"] = json!(proof);
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed_snapshot() -> OwnerNativePairSnapshot {
        OwnerNativePairSnapshot {
            machine_id: Uuid::parse_str("019a1b10-0000-7000-8000-000000000101").unwrap(),
            machine_name: "synthetic".to_owned(),
            harness: "opencode".to_owned(),
            profile: "native-main".to_owned(),
            usage_source: "usage-main".to_owned(),
            generation: 7,
            account_revision: 3,
            source_profile_id: Uuid::from_u128(11),
            source_binding_revision: Uuid::from_u128(12),
            native_profile_id: Uuid::from_u128(13),
            native_revision: Uuid::from_u128(14),
            approved: false,
            delegates_allowed: false,
            owner_auto_allowed: false,
            delegate_auto_allowed: false,
            delegation_revision: 0,
            auto_revision: 0,
            live_revision: Some("opaque-live-revision".to_owned()),
            live: LivePairStatus::Available,
            restore_generation: Uuid::from_u128(22),
            saved_revision: "opaque-saved-revision".to_owned(),
            approval_id: None,
        }
    }

    #[test]
    fn fixed_projection_revision_is_js_safe_and_binds_private_evidence() {
        let snapshot = fixed_snapshot();
        let value = projection(&snapshot);
        let raw = revision_of(&value);
        let safe = js_safe_revision(&value);
        assert_eq!(raw, 8_600_246_676_570_510_956);
        assert_eq!(safe, 7_378_587_547_604_588);
        assert!(!(0..=9_007_199_254_740_991).contains(&raw));
        assert!((0..=9_007_199_254_740_991).contains(&safe));
        assert_eq!(safe as f64 as i64, safe);
        assert_ne!(raw as f64 as i64, raw);

        let owner = Uuid::from_u128(21);
        let restore = Uuid::from_u128(22);
        let basis = pin_basis(&snapshot, &value, safe, restore).expect("private pin basis");
        let binding = EvidenceBinding {
            kind: KIND.to_owned(),
            resource_id: Some(snapshot.machine_id),
            projection_hash: settings_evidence::projection_hash(&value, safe),
            visible_revision: safe,
            basis: basis.clone(),
            access_fingerprint: access_fingerprint(owner),
        };
        assert!(verify_snapshot_binding(&snapshot, &binding, owner));
        assert_eq!(
            pin_from_basis(&basis)
                .expect("private pin")
                .live_revision
                .as_str(),
            "opaque-live-revision"
        );

        let mut raw_basis = basis.clone();
        raw_basis["revision"] = json!(raw);
        let raw_binding = EvidenceBinding {
            visible_revision: raw,
            projection_hash: settings_evidence::projection_hash(&value, raw),
            basis: raw_basis,
            ..binding.clone()
        };
        assert!(!verify_snapshot_binding(&snapshot, &raw_binding, owner));

        let mut changed = snapshot.clone();
        changed.live_revision = Some("opaque-live-revision-changed".to_owned());
        assert!(!verify_snapshot_binding(&changed, &binding, owner));
    }
}
