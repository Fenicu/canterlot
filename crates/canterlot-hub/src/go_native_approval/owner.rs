//! Предпросмотр и решения владельца. Сохранённая ревизия позволяет отозвать
//! доступ без машины. Для включения нужна ещё и точная живая привязка.
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use canterlot_proto::go_native_execution::offers_data_incarnation;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, Postgres, Transaction};
use utoipa::ToSchema;
use uuid::Uuid;

use super::{
    ApprovalError, GenerationRow, Outcome, Preview, Scope, authority, confirm_in_tx,
    disable_locked, load_active_approval, load_generation, lock_machine_in_tx, preview_in_tx,
    proof, recovery_measured,
};
use crate::{go_usage, idempotency, session::Registry};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoNativePairView {
    pub machine_name: String,
    pub harness: String,
    pub profile: String,
    pub usage_source: String,
    pub generation: i64,
    pub account_revision: i64,
    pub approved: bool,
    pub delegates_allowed: bool,
    pub delegation_revision: i64,
    #[serde(default)]
    pub owner_auto_allowed: bool,
    #[serde(default)]
    pub delegate_auto_allowed: bool,
    /// Для отзыва или отключения сохранённого решения.
    pub revision: String,
    /// Для подтверждения или выдачи разрешения. Не означает допуск к оплате.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_revision: Option<String>,
}

#[derive(Clone, Copy, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum GoNativePairAction {
    Confirm,
    Disable,
    Grant,
    Revoke,
    GrantOwnerAuto,
    RevokeOwnerAuto,
    GrantDelegateAuto,
    RevokeDelegateAuto,
}

#[derive(Clone, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GoNativePairDecision {
    pub action: GoNativePairAction,
    pub revision: String,
}

#[derive(sqlx::FromRow)]
struct Target {
    machine_id: Uuid,
    machine_name: String,
    #[sqlx(flatten)]
    row: GenerationRow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LivePairStatus {
    Available,
    Unavailable(&'static str),
    Unknown(&'static str),
}

#[derive(Clone, Debug)]
pub(crate) struct LiveNativePair {
    pub(crate) machine_id: Uuid,
    pub(crate) harness: String,
    pub(crate) profile: String,
    pub(crate) usage_source: String,
    pub(crate) generation: i64,
    pub(crate) account_revision: i64,
    pub(crate) source_profile_id: Uuid,
    pub(crate) source_binding_revision: Uuid,
    pub(crate) state: String,
    pub(crate) live: LivePairStatus,
}

struct TargetLive {
    preview: Option<Preview>,
    live_revision: Option<String>,
    status: LivePairStatus,
}

impl TargetLive {
    fn available(preview: Preview, revision: String) -> Self {
        Self {
            preview: Some(preview),
            live_revision: Some(revision),
            status: LivePairStatus::Available,
        }
    }

    fn unavailable(reason: &'static str) -> Self {
        Self {
            preview: None,
            live_revision: None,
            status: LivePairStatus::Unavailable(reason),
        }
    }

    fn unknown(reason: &'static str) -> Self {
        Self {
            preview: None,
            live_revision: None,
            status: LivePairStatus::Unknown(reason),
        }
    }
}

async fn targets(
    conn: &mut PgConnection,
    owner: Uuid,
    restore: Uuid,
) -> Result<Vec<Target>, sqlx::Error> {
    sqlx::query_as(
        "select g.*, m.name as machine_name from go_native_pair_generations g
           join machines m on m.id=g.machine_id and m.owner_id=g.owner_id
          where g.owner_id=$1 and g.restore_generation=$2 and g.state <> 'invalid'
          order by g.usage_source, m.name, g.harness, g.profile_name, g.machine_id",
    )
    .bind(owner)
    .bind(restore)
    .fetch_all(&mut *conn)
    .await
}

struct Snapshot {
    view: GoNativePairView,
    preview: Option<Preview>,
    change: Option<authority::DelegationChange>,
    auto_revision: i64,
    live: LivePairStatus,
}

impl Snapshot {
    fn matches(&self, decision: &GoNativePairDecision) -> bool {
        use GoNativePairAction::*;
        match decision.action {
            Confirm | Grant | GrantOwnerAuto | GrantDelegateAuto => {
                self.view.live_revision.as_ref() == Some(&decision.revision)
            }
            Disable | Revoke | RevokeOwnerAuto | RevokeDelegateAuto => {
                self.view.revision == decision.revision
            }
        }
    }
}

/// Публичные факты и приватные закрепления одной видимой пары владельца.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OwnerNativePairSnapshot {
    pub(crate) machine_id: Uuid,
    pub(crate) machine_name: String,
    pub(crate) harness: String,
    pub(crate) profile: String,
    pub(crate) usage_source: String,
    pub(crate) generation: i64,
    pub(crate) account_revision: i64,
    pub(crate) source_profile_id: Uuid,
    pub(crate) source_binding_revision: Uuid,
    pub(crate) native_profile_id: Uuid,
    pub(crate) native_revision: Uuid,
    pub(crate) approved: bool,
    pub(crate) delegates_allowed: bool,
    pub(crate) owner_auto_allowed: bool,
    pub(crate) delegate_auto_allowed: bool,
    pub(crate) delegation_revision: i64,
    pub(crate) auto_revision: i64,
    pub(crate) live_revision: Option<String>,
    pub(crate) live: LivePairStatus,
    pub(crate) restore_generation: Uuid,
    pub(crate) saved_revision: String,
    pub(crate) approval_id: Option<Uuid>,
}

/// Точный выбор нативной пары для внутренних проверок и подтверждения.
#[derive(Clone, Copy)]
pub(crate) struct NativePairSelector<'a> {
    pub(crate) machine_id: Uuid,
    pub(crate) harness: &'a str,
    pub(crate) profile: &'a str,
    pub(crate) usage_source: &'a str,
}

/// Подготовленная под всеми замками пара; предпросмотр остаётся непрозрачным.
pub(crate) struct PreparedNativeConfirm {
    pub(crate) snapshot: OwnerNativePairSnapshot,
    pub(crate) preview: Preview,
}

/// Подготовленная под всеми замками пара для одного из шести действий.
pub(crate) struct PreparedNativeAction {
    pub(crate) snapshot: OwnerNativePairSnapshot,
}

fn owner_snapshot(target: &Target, snapshot: &Snapshot) -> OwnerNativePairSnapshot {
    let view = &snapshot.view;
    let row = &target.row;
    OwnerNativePairSnapshot {
        machine_id: target.machine_id,
        machine_name: target.machine_name.clone(),
        harness: row.harness.clone(),
        profile: row.profile_name.clone(),
        usage_source: row.usage_source.clone(),
        generation: row.generation,
        account_revision: row.account_revision,
        source_profile_id: row.source_profile_id,
        source_binding_revision: row.source_binding_revision,
        native_profile_id: row.native_profile_id,
        native_revision: row.native_revision,
        approved: view.approved,
        delegates_allowed: view.delegates_allowed,
        owner_auto_allowed: view.owner_auto_allowed,
        delegate_auto_allowed: view.delegate_auto_allowed,
        delegation_revision: view.delegation_revision,
        auto_revision: snapshot.auto_revision,
        live_revision: view.live_revision.clone(),
        live: snapshot.live,
        restore_generation: row.restore_generation,
        saved_revision: view.revision.clone(),
        approval_id: snapshot.change.as_ref().map(|change| change.approval_id),
    }
}

async fn lock_target_in_tx(
    conn: &mut PgConnection,
    registry: &Registry,
    owner: Uuid,
    restore: Uuid,
    limits: &crate::config::LimitsConfig,
    mut target: Target,
    enabling: bool,
) -> Result<Option<(Target, Snapshot)>, ApprovalError> {
    let machine = target.machine_id;
    if !lock_machine_in_tx(conn, owner, machine).await? {
        return Ok(None);
    }
    go_usage::legacy_drain::lock_owner_in_tx(conn, owner).await?;
    let Some(row) = load_generation(
        conn,
        owner,
        machine,
        &target.row.harness,
        &target.row.profile_name,
        true,
    )
    .await?
    else {
        return Ok(None);
    };
    if row.restore_generation != restore || row.state == "invalid" {
        return Ok(None);
    }
    if enabling {
        go_usage::lock_poll_pair_in_tx(conn, owner, &row.usage_source).await?;
    }
    target.machine_name =
        sqlx::query_scalar("select name from machines where owner_id=$1 and id=$2")
            .bind(owner)
            .bind(machine)
            .fetch_one(&mut *conn)
            .await?;
    target.row = row;
    let current = target
        .snapshot(conn, registry, owner, enabling, limits)
        .await?;
    Ok(Some((target, current)))
}

impl Target {
    async fn live(
        &self,
        conn: &mut PgConnection,
        registry: &Registry,
        owner: Uuid,
        revision: &str,
        limits: &crate::config::LimitsConfig,
    ) -> Result<TargetLive, ApprovalError> {
        let machine = self.machine_id;
        let row = &self.row;
        if row.state != "ready" {
            return Ok(TargetLive::unknown("profile_state_uncertain"));
        }
        let Some(control) = registry.connection_id(machine) else {
            return Ok(TargetLive::unknown("live_catalog_unavailable"));
        };
        if !registry
            .capabilities_for_connection(machine, control)
            .is_some_and(|caps| offers_data_incarnation(&caps))
        {
            return Ok(TargetLive::unavailable("capability_missing"));
        }
        if registry
            .native_catalog_snapshot(owner, machine, control, row.restore_generation)
            .is_none()
        {
            return Ok(TargetLive::unknown("live_catalog_unavailable"));
        }
        let scope = Scope {
            owner,
            machine,
            control,
            restore: row.restore_generation,
        };
        let Some(epoch) =
            proof::verified_activation_in_tx(conn, registry, scope, &row.usage_source).await?
        else {
            return Ok(TargetLive::unavailable("pair_not_activated"));
        };
        if !go_usage::has_unique_poll_declaration_in_tx(conn, owner, &row.usage_source, machine)
            .await?
        {
            return Ok(TargetLive::unavailable("poll_source_unavailable"));
        }
        let Some(preview) = preview_in_tx(conn, registry, scope, &row.profile_name).await? else {
            return Ok(TargetLive::unavailable("live_preview_unavailable"));
        };
        let binding = &preview.binding;
        if binding.pair_generation != row.generation || !row.matches_binding(binding) {
            return Ok(TargetLive::unavailable("pair_changed"));
        }
        if !recovery_measured(conn, binding, limits).await? {
            return Ok(TargetLive::unavailable("recovery_measurement_missing"));
        }
        let incarnation = binding.control_incarnation;
        let Some(credential) =
            registry.control_credential_for_incarnation(machine, control, incarnation)
        else {
            return Ok(TargetLive::unavailable("credential_unavailable"));
        };
        if !crate::machines::credential_active(conn, machine, &credential).await? {
            return Ok(TargetLive::unavailable("credential_inactive"));
        }
        let live = idempotency::request_hash(
            "go_native_live_pair",
            &(revision, control, incarnation, epoch),
        );
        Ok(TargetLive::available(preview, URL_SAFE_NO_PAD.encode(live)))
    }

    async fn snapshot(
        &self,
        conn: &mut PgConnection,
        registry: &Registry,
        owner: Uuid,
        check_live: bool,
        limits: &crate::config::LimitsConfig,
    ) -> Result<Snapshot, ApprovalError> {
        let row = &self.row;
        let approval = load_active_approval(
            conn,
            owner,
            self.machine_id,
            &row.harness,
            &row.profile_name,
        )
        .await?
        .filter(|saved| {
            saved.pair_generation == row.generation
                && saved.restore_generation == row.restore_generation
                && row.matches_pins(&saved.pins())
        });
        let mut change = None;
        let mut delegates_allowed = false;
        let mut delegation_revision = 0;
        let mut auto = authority::AutoGrants::default();
        if let Some(saved) = &approval {
            auto = authority::auto_grants(conn, owner, saved.request_id)
                .await?
                .ok_or_else(|| sqlx::Error::Protocol("missing active native approval".into()))?;
            delegation_revision = auto.delegation_revision;
            delegates_allowed = auto.delegation_grant_id.is_some();
            change = Some(authority::DelegationChange {
                owner,
                approval_id: saved.request_id,
                expected_revision: auto.delegation_revision,
            });
        }
        // Внешняя ссылка не содержит идентификаторов. В её расчёт входят обе
        // стороны пары и точное решение, в том числе повторное при тех же метках.
        let saved = idempotency::request_hash(
            "go_native_saved_pair",
            &(
                owner,
                self.machine_id,
                &self.machine_name,
                row.restore_generation,
                &row.harness,
                &row.profile_name,
                row.generation,
                row.native_profile_id,
                row.native_revision,
                &row.usage_source,
                row.source_profile_id,
                row.source_binding_revision,
                row.account_revision,
                approval.as_ref().map(|saved| saved.request_id),
                delegation_revision,
            ),
        );
        // До первого решения сохраняем действительность прежнего предпросмотра.
        let saved = if auto.auto_revision == 0 {
            saved
        } else {
            idempotency::request_hash("go_native_auto_pair", &(saved, auto.auto_revision))
        };
        let revision = URL_SAFE_NO_PAD.encode(saved);
        let (preview, live_revision, live) = if check_live {
            let live = self.live(conn, registry, owner, &revision, limits).await?;
            (live.preview, live.live_revision, live.status)
        } else {
            (None, None, LivePairStatus::Unknown("not_checked"))
        };
        let view = GoNativePairView {
            machine_name: self.machine_name.clone(),
            harness: row.harness.clone(),
            profile: row.profile_name.clone(),
            usage_source: row.usage_source.clone(),
            generation: row.generation,
            account_revision: row.account_revision,
            approved: approval.is_some(),
            delegates_allowed,
            owner_auto_allowed: auto.owner_auto_grant_id.is_some(),
            delegate_auto_allowed: auto.delegate_auto_grant_id.is_some(),
            delegation_revision,
            revision,
            live_revision,
        };
        Ok(Snapshot {
            view,
            preview,
            change,
            auto_revision: auto.auto_revision,
            live,
        })
    }
}

/// Для новой подписки проверяем тот же живой профиль ещё до активации
/// источника. Регистрация квоты не заменяет последующее решение о запуске.
pub(crate) async fn registration_revision_in_tx(
    conn: &mut sqlx::PgConnection,
    registry: &Registry,
    owner: Uuid,
    machine: Uuid,
    restore: Uuid,
    account: &str,
) -> Result<Option<Vec<u8>>, sqlx::Error> {
    let Some(control) = registry.connection_id(machine) else {
        return Ok(None);
    };
    let Some(live) = registry.native_catalog_snapshot(owner, machine, control, restore) else {
        return Ok(None);
    };
    let Some(entry) = live
        .catalog
        .entries
        .iter()
        .find(|e| e.usage_source == account)
    else {
        return Ok(None);
    };
    let scope = Scope {
        owner,
        machine,
        control,
        restore,
    };
    let Some(preview) = preview_in_tx(conn, registry, scope, &entry.profile_name)
        .await
        .map_err(|ApprovalError::Db(error)| error)?
    else {
        return Ok(None);
    };
    let b = preview.binding;
    let Some(credential) =
        registry.control_credential_for_incarnation(machine, control, live.incarnation)
    else {
        return Ok(None);
    };
    if b.pins.usage_source != account
        || b.control_incarnation != live.incarnation
        || !crate::machines::credential_active(conn, machine, &credential).await?
        || registry
            .go_native_start_data(crate::session::NativeCommandScope {
                owner,
                machine,
                connection: control,
                restore,
                incarnation: live.incarnation,
                report_generation: live.report_generation,
            })
            .is_none()
    {
        return Ok(None);
    }
    Ok(Some(idempotency::request_hash(
        "go_native_registration",
        &(
            restore,
            control,
            b.control_incarnation,
            b.harness,
            b.profile_name,
            b.pair_generation,
            b.pins.native_profile_id,
            b.pins.native_revision,
            b.pins.source_profile_id,
            b.pins.source_binding_revision,
            b.pins.account_revision,
        ),
    )))
}

/// Сохранённые нативные профили и их активные разрешения без живого допуска,
/// доказательств решения и закрытых закреплений. Живое соединение здесь не
/// проверяется: вызывающий обязан отдельно назвать неизвестность живого состояния.
#[derive(Clone, Debug)]
pub(crate) struct StoredNativeProfile {
    pub(crate) machine_id: Uuid,
    pub(crate) machine_name: String,
    pub(crate) harness: String,
    pub(crate) profile: String,
    pub(crate) usage_source: String,
    pub(crate) generation: i64,
    pub(crate) state: String,
    pub(crate) account_revision: i64,
    pub(crate) source_profile_id: Uuid,
    pub(crate) source_binding_revision: Uuid,
    pub(crate) approved: bool,
    pub(crate) delegates_allowed: bool,
    pub(crate) owner_auto_allowed: bool,
    pub(crate) delegate_auto_allowed: bool,
    pub(crate) delegation_revision: i64,
    pub(crate) auto_revision: i64,
}

pub(crate) async fn stored_profiles_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    restore: Uuid,
) -> Result<Vec<StoredNativeProfile>, sqlx::Error> {
    let mut targets: Vec<Target> = sqlx::query_as(
        "select g.*, m.name as machine_name from go_native_pair_generations g
           join machines m on m.id=g.machine_id and m.owner_id=g.owner_id
          where g.owner_id=$1 and g.restore_generation=$2 and g.state <> 'invalid'
          order by g.usage_source, m.name, g.harness, g.profile_name, g.machine_id",
    )
    .bind(owner)
    .bind(restore)
    .fetch_all(&mut *conn)
    .await?;
    targets.sort_by(|left, right| {
        left.row
            .usage_source
            .as_bytes()
            .cmp(right.row.usage_source.as_bytes())
            .then_with(|| left.machine_id.as_bytes().cmp(right.machine_id.as_bytes()))
            .then_with(|| {
                left.row
                    .harness
                    .as_bytes()
                    .cmp(right.row.harness.as_bytes())
            })
            .then_with(|| {
                left.row
                    .profile_name
                    .as_bytes()
                    .cmp(right.row.profile_name.as_bytes())
            })
    });
    let mut out = Vec::with_capacity(targets.len());
    for target in targets {
        let row = target.row;
        let approval = load_active_approval(
            conn,
            owner,
            target.machine_id,
            &row.harness,
            &row.profile_name,
        )
        .await?
        .filter(|saved| {
            saved.pair_generation == row.generation
                && saved.restore_generation == row.restore_generation
                && row.matches_pins(&saved.pins())
        });
        let auto = match &approval {
            Some(saved) => authority::auto_grants(conn, owner, saved.request_id).await?,
            None => None,
        };
        let approved = approval.is_some();
        out.push(StoredNativeProfile {
            machine_id: target.machine_id,
            machine_name: target.machine_name,
            harness: row.harness,
            profile: row.profile_name,
            usage_source: row.usage_source,
            generation: row.generation,
            state: row.state,
            account_revision: row.account_revision,
            source_profile_id: row.source_profile_id,
            source_binding_revision: row.source_binding_revision,
            approved,
            delegates_allowed: auto
                .as_ref()
                .is_some_and(|grants| grants.delegation_grant_id.is_some()),
            owner_auto_allowed: auto
                .as_ref()
                .is_some_and(|grants| grants.owner_auto_grant_id.is_some()),
            delegate_auto_allowed: auto
                .as_ref()
                .is_some_and(|grants| grants.delegate_auto_grant_id.is_some()),
            delegation_revision: auto.as_ref().map_or(0, |grants| grants.delegation_revision),
            auto_revision: auto.as_ref().map_or(0, |grants| grants.auto_revision),
        });
    }
    Ok(out)
}

pub(crate) async fn inventory_in_tx(
    conn: &mut PgConnection,
    registry: &Registry,
    owner: Uuid,
    restore: Uuid,
    limits: &crate::config::LimitsConfig,
) -> Result<Vec<GoNativePairView>, ApprovalError> {
    let mut views = Vec::new();
    for target in targets(conn, owner, restore).await? {
        views.push(
            target
                .snapshot(conn, registry, owner, true, limits)
                .await?
                .view,
        );
    }
    Ok(views)
}

pub(crate) async fn live_pairs_in_tx(
    conn: &mut PgConnection,
    registry: &Registry,
    owner: Uuid,
    restore: Uuid,
    limits: &crate::config::LimitsConfig,
) -> Result<Vec<LiveNativePair>, ApprovalError> {
    let mut pairs = Vec::new();
    for target in targets(conn, owner, restore).await? {
        let snapshot = target.snapshot(conn, registry, owner, true, limits).await?;
        let row = &target.row;
        pairs.push(LiveNativePair {
            machine_id: target.machine_id,
            harness: row.harness.clone(),
            profile: row.profile_name.clone(),
            usage_source: row.usage_source.clone(),
            generation: row.generation,
            account_revision: row.account_revision,
            source_profile_id: row.source_profile_id,
            source_binding_revision: row.source_binding_revision,
            state: row.state.clone(),
            live: snapshot.live,
        });
    }
    Ok(pairs)
}

/// Точная видимая пара владельца без блокировок: только чтение в снимке вызывающего.
pub(crate) async fn owner_native_pair_in_tx(
    conn: &mut PgConnection,
    registry: &Registry,
    owner: Uuid,
    restore: Uuid,
    limits: &crate::config::LimitsConfig,
    selector: &NativePairSelector<'_>,
) -> Result<Option<OwnerNativePairSnapshot>, ApprovalError> {
    let NativePairSelector {
        machine_id,
        harness,
        profile,
        usage_source,
    } = *selector;
    let mut found = Vec::new();
    for target in targets(conn, owner, restore).await? {
        let row = &target.row;
        if target.machine_id != machine_id
            || row.harness != harness
            || row.profile_name != profile
            || row.usage_source != usage_source
        {
            continue;
        }
        let snapshot = target.snapshot(conn, registry, owner, true, limits).await?;
        found.push(owner_snapshot(&target, &snapshot));
    }
    if found.len() == 1 {
        Ok(found.pop())
    } else {
        Ok(None)
    }
}

/// Взять все замки прямого решения и вернуть точную текущую пару для подтверждения.
pub(crate) async fn prepare_confirm_in_tx(
    conn: &mut PgConnection,
    registry: &Registry,
    owner: Uuid,
    restore: Uuid,
    limits: &crate::config::LimitsConfig,
    selector: &NativePairSelector<'_>,
) -> Result<Option<PreparedNativeConfirm>, ApprovalError> {
    let NativePairSelector {
        machine_id,
        harness,
        profile,
        usage_source,
    } = *selector;
    crate::conversations::lock_owner(conn, owner).await?;
    let mut selected = None;
    for target in targets(conn, owner, restore).await? {
        let row = &target.row;
        if target.machine_id != machine_id
            || row.harness != harness
            || row.profile_name != profile
            || row.usage_source != usage_source
        {
            continue;
        }
        if selected.is_some() {
            return Ok(None);
        }
        selected = Some(target);
    }
    let Some(mut target) = selected else {
        return Ok(None);
    };
    if !lock_machine_in_tx(conn, owner, machine_id).await? {
        return Ok(None);
    }
    go_usage::legacy_drain::lock_owner_in_tx(conn, owner).await?;
    let Some(row) = load_generation(conn, owner, machine_id, harness, profile, true).await? else {
        return Ok(None);
    };
    if row.restore_generation != restore
        || row.state != "ready"
        || row.harness != harness
        || row.profile_name != profile
        || row.usage_source != usage_source
        || row.generation != target.row.generation
        || !row.matches_pins(&target.row.pins())
    {
        return Ok(None);
    }
    go_usage::lock_poll_pair_in_tx(conn, owner, &row.usage_source).await?;
    target.machine_name =
        sqlx::query_scalar("select name from machines where owner_id=$1 and id=$2")
            .bind(owner)
            .bind(machine_id)
            .fetch_one(&mut *conn)
            .await?;
    target.row = row;
    let snapshot = target.snapshot(conn, registry, owner, true, limits).await?;
    if snapshot.live != LivePairStatus::Available
        || snapshot.view.approved
        || snapshot.view.delegates_allowed
        || snapshot.view.owner_auto_allowed
        || snapshot.view.delegate_auto_allowed
        || snapshot.view.live_revision.is_none()
        || snapshot.change.is_some()
    {
        return Ok(None);
    }
    let Some(preview) = snapshot.preview.clone() else {
        return Ok(None);
    };
    Ok(Some(PreparedNativeConfirm {
        snapshot: owner_snapshot(&target, &snapshot),
        preview,
    }))
}

/// Подготовить ровно одно из шести действий под общим порядком замков.
pub(crate) async fn prepare_action_in_tx(
    conn: &mut PgConnection,
    registry: &Registry,
    owner: Uuid,
    restore: Uuid,
    limits: &crate::config::LimitsConfig,
    selector: &NativePairSelector<'_>,
    action: GoNativePairAction,
) -> Result<Option<PreparedNativeAction>, ApprovalError> {
    use GoNativePairAction::*;
    let NativePairSelector {
        machine_id,
        harness,
        profile,
        usage_source,
    } = *selector;
    let enabling = matches!(action, Grant | GrantOwnerAuto | GrantDelegateAuto);
    crate::conversations::lock_owner(conn, owner).await?;
    let mut selected = None;
    for target in targets(conn, owner, restore).await? {
        let row = &target.row;
        if target.machine_id != machine_id
            || row.harness != harness
            || row.profile_name != profile
            || row.usage_source != usage_source
        {
            continue;
        }
        if selected.is_some() {
            return Ok(None);
        }
        selected = Some(target);
    }
    let Some(target) = selected else {
        return Ok(None);
    };
    let Some((target, current)) =
        lock_target_in_tx(conn, registry, owner, restore, limits, target, enabling).await?
    else {
        return Ok(None);
    };
    if !current.view.approved || current.change.is_none() {
        return Ok(None);
    }
    let no_op = match action {
        Grant => current.view.delegates_allowed,
        Revoke => !current.view.delegates_allowed,
        GrantOwnerAuto => current.view.owner_auto_allowed,
        RevokeOwnerAuto => !current.view.owner_auto_allowed,
        GrantDelegateAuto => current.view.delegate_auto_allowed,
        RevokeDelegateAuto => !current.view.delegate_auto_allowed,
        Confirm | Disable => true,
    };
    if no_op
        || (enabling
            && (current.live != LivePairStatus::Available
                || current.preview.is_none()
                || current.view.live_revision.is_none()))
    {
        return Ok(None);
    }
    Ok(Some(PreparedNativeAction {
        snapshot: owner_snapshot(&target, &current),
    }))
}

/// Завершить подтверждение уже подготовленной пары общим писателем решений.
pub(crate) async fn confirm_prepared_in_tx(
    conn: &mut PgConnection,
    registry: &Registry,
    owner: Uuid,
    preview: &Preview,
    limits: &crate::config::LimitsConfig,
) -> Result<Outcome, ApprovalError> {
    confirm_in_tx(conn, registry, owner, preview, Uuid::now_v7(), limits).await
}

pub(crate) async fn decide_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    owner: Uuid,
    restore: Uuid,
    limits: &crate::config::LimitsConfig,
    decision: &GoNativePairDecision,
) -> Result<bool, ApprovalError> {
    use GoNativePairAction::*;
    let enabling = matches!(
        decision.action,
        Confirm | Grant | GrantOwnerAuto | GrantDelegateAuto
    );
    crate::conversations::lock_owner(tx, owner).await?;
    for target in targets(tx, owner, restore).await? {
        if !target
            .snapshot(tx, registry, owner, enabling, limits)
            .await?
            .matches(decision)
        {
            continue;
        }
        // Первый поиск только определяет машину. Повторяем проверку под теми
        // же замками, что и при выдаче полномочий.
        let machine = target.machine_id;
        let Some((target, current)) =
            lock_target_in_tx(tx, registry, owner, restore, limits, target, enabling).await?
        else {
            return Ok(false);
        };
        if !current.matches(decision) {
            return Ok(false);
        }
        if matches!(decision.action, Confirm) {
            let selector = NativePairSelector {
                machine_id: machine,
                harness: &target.row.harness,
                profile: &target.row.profile_name,
                usage_source: &target.row.usage_source,
            };
            let Some(prepared) =
                prepare_confirm_in_tx(tx, registry, owner, restore, limits, &selector).await?
            else {
                return Ok(false);
            };
            if prepared.snapshot.live_revision.as_deref() != Some(decision.revision.as_str()) {
                return Ok(false);
            }
            return Ok(matches!(
                confirm_prepared_in_tx(tx, registry, owner, &prepared.preview, limits).await?,
                Outcome::Applied(_)
            ));
        }
        return match (decision.action, current.preview, current.change) {
            (Confirm, _, _) => Ok(false),
            (Disable, _, Some(_)) => disable_locked(tx, owner, machine, &target.row).await,
            (Grant, Some(preview), Some(change)) => {
                Ok(authority::grant_in_tx(tx, registry, &preview, change)
                    .await?
                    .is_some())
            }
            (Revoke, _, Some(change)) => Ok(authority::revoke_in_tx(tx, change).await?.is_some()),
            (
                action
                @ (GrantOwnerAuto | GrantDelegateAuto | RevokeOwnerAuto | RevokeDelegateAuto),
                preview,
                Some(change),
            ) => {
                if enabling {
                    let Some(preview) = preview else {
                        return Ok(false);
                    };
                    if !super::validate_live_preview(tx, registry, &preview.binding).await? {
                        return Ok(false);
                    }
                }
                let delegate = matches!(action, GrantDelegateAuto | RevokeDelegateAuto);
                let grant = enabling.then(Uuid::now_v7);
                let result = sqlx::query(
                    "update go_native_owner_approvals set auto_revision=auto_revision+1,
                       owner_auto_grant_id=case when $4 then owner_auto_grant_id else $5 end,
                       delegate_auto_grant_id=case when $4 then $5 else delegate_auto_grant_id end
                     where owner_id=$1 and request_id=$2 and state='active' and auto_revision=$3
                       and ($5::uuid is null or (case when $4 then delegate_auto_grant_id else owner_auto_grant_id end) is null)"
                ).bind(owner).bind(change.approval_id).bind(current.auto_revision).bind(delegate).bind(grant)
                 .execute(&mut **tx).await?;
                Ok(result.rows_affected() == 1)
            }
            _ => Ok(false),
        };
    }
    Ok(false)
}
