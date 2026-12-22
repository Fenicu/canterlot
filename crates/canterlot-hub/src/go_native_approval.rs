//! Внутренняя граница явного решения владельца для нативного профиля Go.
//!
//! Модуль только называет проверенную пару «нативный профиль — источник опроса»
//! и хранит решение владельца. Он не запускает профиль, не опрашивает провайдера,
//! не меняет права, тарификацию, старый канал и расписание. Допуск здесь — лишь
//! `Unapproved` или `AwaitingFreshPoll`: успешность будущих опросов и свежесть
//! проверяет следующий шаг.

use std::collections::{BTreeMap, BTreeSet};

use canterlot_proto::go_declarations::canonical_uuid;
use canterlot_proto::limits::valid_account;
use canterlot_proto::worker::v1::{GoCatalogState, GoNativeCatalog, GoNativeCatalogEntry};
use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::go_declarations::{self, NativeCatalogCandidate, SourceState};
use crate::session::{EffectiveNativeSource, Registry};

/// Точная живая область владельца: машина, управляющее соединение и поколение
/// восстановления установки.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scope {
    pub owner: Uuid,
    pub machine: Uuid,
    pub control: Uuid,
    pub restore: Uuid,
}

/// Точные закрепления решения владельца. Планарная структура держит все поля
/// непрозрачного предпросмотра и одновременно служит сравнением для повтора.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PairBinding {
    owner: Uuid,
    machine: Uuid,
    control: Uuid,
    restore: Uuid,
    harness: String,
    profile_name: String,
    native_profile_id: Uuid,
    native_revision: Uuid,
    usage_source: String,
    source_profile_id: Uuid,
    source_binding_revision: Uuid,
    account_revision: i64,
    pair_generation: i64,
}

impl PairBinding {
    fn scope(&self) -> Scope {
        Scope {
            owner: self.owner,
            machine: self.machine,
            control: self.control,
            restore: self.restore,
        }
    }

    fn validate(&self) -> bool {
        valid_scope(self.scope())
            && matches!(self.harness.as_str(), "pi" | "opencode")
            && valid_account(&self.profile_name)
            && valid_account(&self.usage_source)
            && !self.native_profile_id.is_nil()
            && !self.native_revision.is_nil()
            && !self.source_profile_id.is_nil()
            && !self.source_binding_revision.is_nil()
            && self.account_revision > 0
            && self.pair_generation > 0
    }
}

/// Непрозрачный снимок точной пары, представленной владельцу для решения.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preview {
    binding: PairBinding,
}

/// Подтверждённое решение с последней начатой попыткой опроса как нижней
/// границей для последующей свежести.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalReceipt {
    pub request_id: Uuid,
    pub attempt_floor: u64,
}

/// Итог точного решения владельца.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Applied(ApprovalReceipt),
    Replay(ApprovalReceipt),
    Rejected,
}

/// Допуск пары для последующих этапов. `Fresh` зарезервирован для #285 и в этой
/// границе не возвращается.
#[derive(Debug, PartialEq, Eq)]
pub enum Eligibility {
    Unapproved,
    AwaitingFreshPoll(ApprovalReceipt),
    Fresh(ApprovalReceipt),
}

/// Ошибка внутренней границы: только сбой чтения или записи базы.
#[derive(Debug, thiserror::Error)]
pub enum ApprovalError {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EffectivePins {
    native_profile_id: Uuid,
    native_revision: Uuid,
    usage_source: String,
    source_profile_id: Uuid,
    source_binding_revision: Uuid,
    account_revision: i64,
}

#[derive(Clone, Debug, sqlx::FromRow)]
struct GenerationRow {
    generation: i64,
    effective: bool,
    native_profile_id: Option<Uuid>,
    native_revision: Option<Uuid>,
    usage_source: Option<String>,
    source_profile_id: Option<Uuid>,
    source_binding_revision: Option<Uuid>,
    account_revision: Option<i64>,
}

impl GenerationRow {
    fn matches_candidate(&self, candidate: &NativeCatalogCandidate) -> bool {
        self.effective
            && self.native_profile_id == Some(candidate.native_profile_id)
            && self.native_revision == Some(candidate.native_revision)
            && self.usage_source.as_deref() == Some(candidate.usage_source.as_str())
            && self.source_profile_id == Some(candidate.source_profile_id)
            && self.source_binding_revision == Some(candidate.source_binding_revision)
            && self.account_revision == Some(candidate.account_revision)
    }

    fn matches_binding(&self, binding: &PairBinding) -> bool {
        self.effective
            && self.native_profile_id == Some(binding.native_profile_id)
            && self.native_revision == Some(binding.native_revision)
            && self.usage_source.as_deref() == Some(binding.usage_source.as_str())
            && self.source_profile_id == Some(binding.source_profile_id)
            && self.source_binding_revision == Some(binding.source_binding_revision)
            && self.account_revision == Some(binding.account_revision)
    }

    fn matches_pins(&self, pins: Option<&EffectivePins>) -> bool {
        match pins {
            None => !self.effective,
            Some(pins) => {
                self.effective
                    && self.native_profile_id == Some(pins.native_profile_id)
                    && self.native_revision == Some(pins.native_revision)
                    && self.usage_source.as_deref() == Some(pins.usage_source.as_str())
                    && self.source_profile_id == Some(pins.source_profile_id)
                    && self.source_binding_revision == Some(pins.source_binding_revision)
                    && self.account_revision == Some(pins.account_revision)
            }
        }
    }
}

#[derive(Clone, Debug, sqlx::FromRow)]
struct ApprovalRow {
    request_id: Uuid,
    owner_id: Uuid,
    machine_id: Uuid,
    control_id: Uuid,
    restore_generation: Uuid,
    harness: String,
    profile_name: String,
    native_profile_id: Uuid,
    native_revision: Uuid,
    usage_source: String,
    source_profile_id: Uuid,
    source_binding_revision: Uuid,
    account_revision: i64,
    pair_generation: i64,
    attempt_floor: i64,
}

impl ApprovalRow {
    fn matches_binding(&self, binding: &PairBinding) -> bool {
        self.owner_id == binding.owner
            && self.machine_id == binding.machine
            && self.control_id == binding.control
            && self.restore_generation == binding.restore
            && self.harness == binding.harness
            && self.profile_name == binding.profile_name
            && self.native_profile_id == binding.native_profile_id
            && self.native_revision == binding.native_revision
            && self.usage_source == binding.usage_source
            && self.source_profile_id == binding.source_profile_id
            && self.source_binding_revision == binding.source_binding_revision
            && self.account_revision == binding.account_revision
            && self.pair_generation == binding.pair_generation
    }

    fn receipt(&self) -> Result<ApprovalReceipt, ApprovalError> {
        let attempt_floor = u64::try_from(self.attempt_floor)
            .map_err(|_| sqlx::Error::Protocol("invalid approval attempt floor".to_owned()))?;
        Ok(ApprovalReceipt {
            request_id: self.request_id,
            attempt_floor,
        })
    }
}

fn valid_scope(scope: Scope) -> bool {
    !scope.owner.is_nil()
        && !scope.machine.is_nil()
        && !scope.control.is_nil()
        && !scope.restore.is_nil()
}

fn binding_from_candidate(
    scope: Scope,
    candidate: &NativeCatalogCandidate,
    pair_generation: i64,
) -> Option<PairBinding> {
    let binding = PairBinding {
        owner: scope.owner,
        machine: scope.machine,
        control: scope.control,
        restore: scope.restore,
        harness: candidate.harness.clone(),
        profile_name: candidate.profile_name.clone(),
        native_profile_id: candidate.native_profile_id,
        native_revision: candidate.native_revision,
        usage_source: candidate.usage_source.clone(),
        source_profile_id: candidate.source_profile_id,
        source_binding_revision: candidate.source_binding_revision,
        account_revision: candidate.account_revision,
        pair_generation,
    };
    binding.validate().then_some(binding)
}

async fn resolve_live_candidate(
    conn: &mut PgConnection,
    registry: &Registry,
    scope: Scope,
    profile: &str,
) -> Result<Option<NativeCatalogCandidate>, sqlx::Error> {
    if !valid_scope(scope) || !valid_account(profile) {
        return Ok(None);
    }
    go_declarations::resolve_native_candidate_in_tx(
        conn,
        registry,
        scope.owner,
        scope.machine,
        scope.control,
        scope.restore,
        profile,
    )
    .await
}

async fn load_generation(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    harness: &str,
    profile_name: &str,
    for_update: bool,
) -> Result<Option<GenerationRow>, sqlx::Error> {
    if for_update {
        sqlx::query_as::<_, GenerationRow>(
            "select generation, effective, native_profile_id, native_revision,
                    usage_source, source_profile_id, source_binding_revision,
                    account_revision
               from go_native_pair_generations
              where owner_id=$1 and machine_id=$2 and harness=$3 and profile_name=$4
              for update",
        )
        .bind(owner_id)
        .bind(machine_id)
        .bind(harness)
        .bind(profile_name)
        .fetch_optional(&mut *conn)
        .await
    } else {
        sqlx::query_as::<_, GenerationRow>(
            "select generation, effective, native_profile_id, native_revision,
                    usage_source, source_profile_id, source_binding_revision,
                    account_revision
               from go_native_pair_generations
              where owner_id=$1 and machine_id=$2 and harness=$3 and profile_name=$4",
        )
        .bind(owner_id)
        .bind(machine_id)
        .bind(harness)
        .bind(profile_name)
        .fetch_optional(&mut *conn)
        .await
    }
}

async fn load_approval_by_request(
    conn: &mut PgConnection,
    request_id: Uuid,
) -> Result<Option<ApprovalRow>, sqlx::Error> {
    sqlx::query_as::<_, ApprovalRow>(
        "select request_id, owner_id, machine_id, control_id, restore_generation,
                harness, profile_name, native_profile_id, native_revision, usage_source,
                source_profile_id, source_binding_revision, account_revision,
                pair_generation, attempt_floor
           from go_native_owner_approvals
          where request_id=$1",
    )
    .bind(request_id)
    .fetch_optional(&mut *conn)
    .await
}

async fn load_active_approval(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    harness: &str,
    profile_name: &str,
) -> Result<Option<ApprovalRow>, sqlx::Error> {
    sqlx::query_as::<_, ApprovalRow>(
        "select request_id, owner_id, machine_id, control_id, restore_generation,
                harness, profile_name, native_profile_id, native_revision, usage_source,
                source_profile_id, source_binding_revision, account_revision,
                pair_generation, attempt_floor
           from go_native_owner_approvals
          where owner_id=$1 and machine_id=$2 and harness=$3 and profile_name=$4
            and state='active'",
    )
    .bind(owner_id)
    .bind(machine_id)
    .bind(harness)
    .bind(profile_name)
    .fetch_optional(&mut *conn)
    .await
}

async fn revoke_active_approvals(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    harness: &str,
    profile_name: &str,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update go_native_owner_approvals
            set state='revoked', revoked_at=$5
          where owner_id=$1 and machine_id=$2 and harness=$3 and profile_name=$4
            and state='active'",
    )
    .bind(owner_id)
    .bind(machine_id)
    .bind(harness)
    .bind(profile_name)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn lock_machine_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let found: Option<Uuid> =
        sqlx::query_scalar("select id from machines where id=$1 and owner_id=$2 for no key update")
            .bind(machine_id)
            .bind(owner_id)
            .fetch_optional(&mut *conn)
            .await?;
    Ok(found.is_some())
}

async fn transaction_now_in_tx(conn: &mut PgConnection) -> Result<DateTime<Utc>, sqlx::Error> {
    sqlx::query_scalar("select transaction_timestamp()")
        .fetch_one(&mut *conn)
        .await
}

fn effective_pins(
    entry: &GoNativeCatalogEntry,
    sources: &[EffectiveNativeSource],
) -> Option<EffectivePins> {
    if GoCatalogState::try_from(entry.catalog_state).ok() != Some(GoCatalogState::Ready)
        || !canonical_uuid(&entry.native_profile_id)
        || !canonical_uuid(&entry.native_revision)
    {
        return None;
    }
    let native_profile_id = Uuid::parse_str(&entry.native_profile_id).ok()?;
    let native_revision = Uuid::parse_str(&entry.native_revision).ok()?;
    if native_profile_id.is_nil() || native_revision.is_nil() {
        return None;
    }
    let source = sources
        .iter()
        .find(|source| source.account == entry.usage_source)?;
    if source.source_state != SourceState::Ready
        || source.profile_id.is_nil()
        || source.binding_revision.is_nil()
        || source.account_revision <= 0
    {
        return None;
    }
    Some(EffectivePins {
        native_profile_id,
        native_revision,
        usage_source: entry.usage_source.clone(),
        source_profile_id: source.profile_id,
        source_binding_revision: source.binding_revision,
        account_revision: source.account_revision,
    })
}

/// Наблюдать действующие личности всех пар машины в зафиксированном отчёте.
/// Явно изменившаяся или исчезнувшая пара сразу получает новое поколение и
/// теряет активные решения; одинаковый отчёт не двигает поколение. Временное
/// отсутствие необязательного поля лишь скрывает живые доказательства: строка
/// становится недействующей без нового поколения, а возврат другой/той же пары
/// затем меняет подпись и отзывает прежние решения.
pub(crate) async fn reconcile_pairs_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    native_catalog: Option<&GoNativeCatalog>,
    effective_sources: &[EffectiveNativeSource],
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    if owner_id.is_nil() || machine_id.is_nil() {
        return Ok(());
    }
    let native_catalog = native_catalog
        .filter(|catalog| canterlot_proto::go_native_catalog::valid_native_catalog(catalog));
    let explicit = native_catalog.is_some();
    let mut entries: BTreeMap<(String, String), Option<EffectivePins>> = BTreeMap::new();
    if let Some(catalog) = native_catalog {
        for entry in &catalog.entries {
            entries.insert(
                (entry.harness.clone(), entry.profile_name.clone()),
                effective_pins(entry, effective_sources),
            );
        }
    }
    let existing_rows: Vec<(String, String)> = sqlx::query_as(
        "select harness, profile_name
           from go_native_pair_generations
          where owner_id=$1 and machine_id=$2
          order by harness, profile_name",
    )
    .bind(owner_id)
    .bind(machine_id)
    .fetch_all(&mut *conn)
    .await?;
    let existing_keys: BTreeSet<(String, String)> = existing_rows.into_iter().collect();
    let mut keys = existing_keys.clone();
    keys.extend(entries.keys().cloned());
    for key in keys {
        let (harness, profile_name) = key;
        let existing = if existing_keys.contains(&(harness.clone(), profile_name.clone())) {
            load_generation(
                &mut *conn,
                owner_id,
                machine_id,
                &harness,
                &profile_name,
                true,
            )
            .await?
        } else {
            None
        };
        let catalog_entry = entries.get(&(harness.clone(), profile_name.clone()));
        let pins = catalog_entry.and_then(|pins| pins.as_ref());
        if let Some(row) = existing {
            if row.matches_pins(pins) {
                continue;
            }
            if !explicit {
                sqlx::query(
                    "update go_native_pair_generations
                        set effective=false, native_profile_id=null,
                            native_revision=null, usage_source=null,
                            source_profile_id=null, source_binding_revision=null,
                            account_revision=null, updated_at=$5
                      where owner_id=$1 and machine_id=$2 and harness=$3 and profile_name=$4",
                )
                .bind(owner_id)
                .bind(machine_id)
                .bind(&harness)
                .bind(&profile_name)
                .bind(now)
                .execute(&mut *conn)
                .await?;
            } else {
                let (
                    native_profile_id,
                    native_revision,
                    usage_source,
                    source_profile_id,
                    source_binding_revision,
                    account_revision,
                ) = match pins {
                    Some(pins) => (
                        Some(pins.native_profile_id),
                        Some(pins.native_revision),
                        Some(pins.usage_source.as_str()),
                        Some(pins.source_profile_id),
                        Some(pins.source_binding_revision),
                        Some(pins.account_revision),
                    ),
                    None => (None, None, None, None, None, None),
                };
                sqlx::query(
                    "update go_native_pair_generations
                        set generation=generation+1, effective=$5,
                            native_profile_id=$6, native_revision=$7, usage_source=$8,
                            source_profile_id=$9, source_binding_revision=$10,
                            account_revision=$11, updated_at=$12
                      where owner_id=$1 and machine_id=$2 and harness=$3 and profile_name=$4",
                )
                .bind(owner_id)
                .bind(machine_id)
                .bind(&harness)
                .bind(&profile_name)
                .bind(pins.is_some())
                .bind(native_profile_id)
                .bind(native_revision)
                .bind(usage_source)
                .bind(source_profile_id)
                .bind(source_binding_revision)
                .bind(account_revision)
                .bind(now)
                .execute(&mut *conn)
                .await?;
                revoke_active_approvals(
                    &mut *conn,
                    owner_id,
                    machine_id,
                    &harness,
                    &profile_name,
                    now,
                )
                .await?;
            }
        } else if catalog_entry.is_some() {
            let (
                native_profile_id,
                native_revision,
                usage_source,
                source_profile_id,
                source_binding_revision,
                account_revision,
            ) = match pins {
                Some(pins) => (
                    Some(pins.native_profile_id),
                    Some(pins.native_revision),
                    Some(pins.usage_source.as_str()),
                    Some(pins.source_profile_id),
                    Some(pins.source_binding_revision),
                    Some(pins.account_revision),
                ),
                None => (None, None, None, None, None, None),
            };
            sqlx::query(
                "insert into go_native_pair_generations
                   (owner_id, machine_id, harness, profile_name, generation, effective,
                    native_profile_id, native_revision, usage_source, source_profile_id,
                    source_binding_revision, account_revision, updated_at)
                 values ($1, $2, $3, $4, 1, $5, $6, $7, $8, $9, $10, $11, $12)",
            )
            .bind(owner_id)
            .bind(machine_id)
            .bind(&harness)
            .bind(&profile_name)
            .bind(pins.is_some())
            .bind(native_profile_id)
            .bind(native_revision)
            .bind(usage_source)
            .bind(source_profile_id)
            .bind(source_binding_revision)
            .bind(account_revision)
            .bind(now)
            .execute(&mut *conn)
            .await?;
        }
    }
    Ok(())
}

/// Представить живую готовую пару для явного решения владельца.
pub async fn preview(
    pool: &PgPool,
    registry: &Registry,
    scope: Scope,
    profile: &str,
) -> Result<Option<Preview>, ApprovalError> {
    if !valid_scope(scope) || !valid_account(profile) {
        return Ok(None);
    }
    let mut conn = pool.acquire().await?;
    let Some(candidate) = resolve_live_candidate(&mut conn, registry, scope, profile).await? else {
        return Ok(None);
    };
    if candidate.profile_name != profile {
        return Ok(None);
    }
    let Some(row) = load_generation(
        &mut conn,
        scope.owner,
        scope.machine,
        &candidate.harness,
        &candidate.profile_name,
        false,
    )
    .await?
    else {
        return Ok(None);
    };
    if !row.matches_candidate(&candidate) {
        return Ok(None);
    }
    let Some(binding) = binding_from_candidate(scope, &candidate, row.generation) else {
        return Ok(None);
    };
    Ok(Some(Preview { binding }))
}

/// Зафиксировать явное решение владельца по представленной паре.
pub async fn confirm(
    pool: &PgPool,
    registry: &Registry,
    owner: Uuid,
    preview: &Preview,
    request_id: Uuid,
) -> Result<Outcome, ApprovalError> {
    if owner.is_nil()
        || request_id.is_nil()
        || !preview.binding.validate()
        || preview.binding.owner != owner
    {
        return Ok(Outcome::Rejected);
    }
    let mut tx = pool.begin().await?;
    crate::conversations::lock_owner(&mut *tx, owner).await?;
    if let Some(existing) = load_approval_by_request(&mut *tx, request_id).await? {
        if existing.matches_binding(&preview.binding) {
            let receipt = existing.receipt()?;
            tx.commit().await?;
            return Ok(Outcome::Replay(receipt));
        }
        return Ok(Outcome::Rejected);
    }
    if !lock_machine_in_tx(&mut *tx, owner, preview.binding.machine).await? {
        return Ok(Outcome::Rejected);
    }
    let Some(row) = load_generation(
        &mut *tx,
        owner,
        preview.binding.machine,
        &preview.binding.harness,
        &preview.binding.profile_name,
        true,
    )
    .await?
    else {
        return Ok(Outcome::Rejected);
    };
    if row.generation != preview.binding.pair_generation || !row.matches_binding(&preview.binding) {
        return Ok(Outcome::Rejected);
    }
    let scope = preview.binding.scope();
    let Some(candidate) =
        resolve_live_candidate(&mut *tx, registry, scope, &preview.binding.profile_name).await?
    else {
        return Ok(Outcome::Rejected);
    };
    let Some(live_binding) = binding_from_candidate(scope, &candidate, row.generation) else {
        return Ok(Outcome::Rejected);
    };
    if live_binding != preview.binding {
        return Ok(Outcome::Rejected);
    }

    crate::go_usage::lock_poll_pair_in_tx(&mut *tx, owner, &preview.binding.usage_source).await?;
    let attempt_floor = match crate::go_usage::load_poll_state_in_tx(
        &mut *tx,
        owner,
        &preview.binding.usage_source,
    )
    .await?
    {
        Some(state) => state.latest_attempt,
        None => 0,
    };
    let floor = i64::try_from(attempt_floor)
        .map_err(|_| sqlx::Error::Protocol("poll attempt out of range".to_owned()))?;
    let now = transaction_now_in_tx(&mut *tx).await?;
    revoke_active_approvals(
        &mut *tx,
        owner,
        preview.binding.machine,
        &preview.binding.harness,
        &preview.binding.profile_name,
        now,
    )
    .await?;
    sqlx::query(
        "insert into go_native_owner_approvals
           (request_id, owner_id, machine_id, control_id, restore_generation,
            harness, profile_name, native_profile_id, native_revision, usage_source,
            source_profile_id, source_binding_revision, account_revision,
            pair_generation, attempt_floor, state)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, 'active')",
    )
    .bind(request_id)
    .bind(owner)
    .bind(preview.binding.machine)
    .bind(preview.binding.control)
    .bind(preview.binding.restore)
    .bind(&preview.binding.harness)
    .bind(&preview.binding.profile_name)
    .bind(preview.binding.native_profile_id)
    .bind(preview.binding.native_revision)
    .bind(&preview.binding.usage_source)
    .bind(preview.binding.source_profile_id)
    .bind(preview.binding.source_binding_revision)
    .bind(preview.binding.account_revision)
    .bind(preview.binding.pair_generation)
    .bind(floor)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Outcome::Applied(ApprovalReceipt {
        request_id,
        attempt_floor,
    }))
}

/// Прочитать текущий допуск пары без побочных действий.
pub async fn eligibility(
    pool: &PgPool,
    registry: &Registry,
    scope: Scope,
    profile: &str,
) -> Result<Eligibility, ApprovalError> {
    if !valid_scope(scope) || !valid_account(profile) {
        return Ok(Eligibility::Unapproved);
    }
    let mut conn = pool.acquire().await?;
    let Some(candidate) = resolve_live_candidate(&mut conn, registry, scope, profile).await? else {
        return Ok(Eligibility::Unapproved);
    };
    if candidate.profile_name != profile {
        return Ok(Eligibility::Unapproved);
    }
    let Some(row) = load_generation(
        &mut conn,
        scope.owner,
        scope.machine,
        &candidate.harness,
        &candidate.profile_name,
        false,
    )
    .await?
    else {
        return Ok(Eligibility::Unapproved);
    };
    if !row.matches_candidate(&candidate) {
        return Ok(Eligibility::Unapproved);
    }
    let Some(binding) = binding_from_candidate(scope, &candidate, row.generation) else {
        return Ok(Eligibility::Unapproved);
    };
    let Some(approval) = load_active_approval(
        &mut conn,
        scope.owner,
        scope.machine,
        &binding.harness,
        &binding.profile_name,
    )
    .await?
    else {
        return Ok(Eligibility::Unapproved);
    };
    if !approval.matches_binding(&binding) {
        return Ok(Eligibility::Unapproved);
    }
    Ok(Eligibility::AwaitingFreshPoll(approval.receipt()?))
}

/// Отозвать решения и устаревшие предпросмотры затронутой живой пары.
pub async fn disable(
    pool: &PgPool,
    registry: &Registry,
    scope: Scope,
    profile: &str,
) -> Result<bool, ApprovalError> {
    if !valid_scope(scope) || !valid_account(profile) {
        return Ok(false);
    }
    let mut tx = pool.begin().await?;
    crate::conversations::lock_owner(&mut *tx, scope.owner).await?;
    if !lock_machine_in_tx(&mut *tx, scope.owner, scope.machine).await? {
        return Ok(false);
    }
    let Some(candidate) = resolve_live_candidate(&mut *tx, registry, scope, profile).await? else {
        return Ok(false);
    };
    if candidate.profile_name != profile {
        return Ok(false);
    }
    let Some(row) = load_generation(
        &mut *tx,
        scope.owner,
        scope.machine,
        &candidate.harness,
        &candidate.profile_name,
        true,
    )
    .await?
    else {
        return Ok(false);
    };
    if !row.matches_candidate(&candidate) {
        return Ok(false);
    }
    let Some(binding) = binding_from_candidate(scope, &candidate, row.generation) else {
        return Ok(false);
    };
    if !row.matches_binding(&binding) {
        return Ok(false);
    }
    let now = transaction_now_in_tx(&mut *tx).await?;
    let changed = sqlx::query(
        "update go_native_pair_generations
            set generation=generation+1, updated_at=$5
          where owner_id=$1 and machine_id=$2 and harness=$3 and profile_name=$4",
    )
    .bind(scope.owner)
    .bind(scope.machine)
    .bind(&binding.harness)
    .bind(&binding.profile_name)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    if changed.rows_affected() != 1 {
        return Ok(false);
    }
    revoke_active_approvals(
        &mut *tx,
        scope.owner,
        scope.machine,
        &binding.harness,
        &binding.profile_name,
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(true)
}

#[cfg(test)]
mod tests;
