//! Внутренняя граница явного решения владельца для нативного профиля Go.
//!
//! Модуль называет проверенную пару «нативный профиль — источник опроса» и
//! хранит согласие владельца независимо от управляющего соединения. Он не
//! запускает профиль, не опрашивает провайдера, не меняет права, тарификацию,
//! старый канал и расписание. `Fresh` здесь подтверждает только допустимый
//! свежий замер точной одобренной пары и никогда не является разрешением на
//! оплату или активацию.

use std::collections::{BTreeMap, BTreeSet};

use canterlot_proto::go_declarations::canonical_uuid;
use canterlot_proto::limits::valid_account;
use canterlot_proto::worker::v1::{GoCatalogState, GoNativeCatalog, GoNativeCatalogEntry};
use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::go_declarations::{self, NativeCatalogCandidate, SourceState};
use crate::session::{EffectiveNativeSource, Registry};

pub(crate) mod authority;
pub(crate) mod auto;
pub mod choices;
pub(crate) mod compact;
mod eligibility;
pub mod owner;
pub use eligibility::{
    NewOperationDecision, NewOperationDenial, PaidOperationFacts, check_new_operation_in_tx,
};
pub(crate) mod journal;
pub(crate) mod lifecycle;
mod proof;
pub(crate) mod reservation;
pub(crate) mod schedule;
pub(crate) mod start;
pub use proof::{ExecutionControl, ExecutionMeasurement, ExecutionProof, prove_execution_in_tx};

/// Вызывающий держит очередь разговора, как при резервировании запуска.
pub(crate) async fn execution_pinned(
    conn: &mut PgConnection,
    execution: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("select go_native_execution_pinned($1)")
        .bind(execution)
        .fetch_one(conn)
        .await
}

/// Точная живая область владельца: машина, управляющее соединение и поколение
/// восстановления установки.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scope {
    pub owner: Uuid,
    pub machine: Uuid,
    pub control: Uuid,
    pub restore: Uuid,
}

/// Последняя известная личность пары: нативный профиль, его ревизия и точные
/// закрепления независимого источника опроса.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct IdentityPins {
    native_profile_id: Uuid,
    native_revision: Uuid,
    usage_source: String,
    source_profile_id: Uuid,
    source_binding_revision: Uuid,
    account_revision: i64,
}

impl IdentityPins {
    fn matches_candidate(&self, candidate: &NativeCatalogCandidate) -> bool {
        self.native_profile_id == candidate.native_profile_id
            && self.native_revision == candidate.native_revision
            && self.usage_source == candidate.usage_source
            && self.source_profile_id == candidate.source_profile_id
            && self.source_binding_revision == candidate.source_binding_revision
            && self.account_revision == candidate.account_revision
    }
}

/// Точные закрепления предпросмотра и решения. Воплощение регистрационного
/// ключа серверного соединения входит в предпросмотр и точный повтор запроса,
/// но не в живое согласие: оно переживает обычное переподключение.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PairBinding {
    owner: Uuid,
    machine: Uuid,
    control: Uuid,
    control_incarnation: Uuid,
    restore: Uuid,
    harness: String,
    profile_name: String,
    pins: IdentityPins,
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
            && !self.control_incarnation.is_nil()
            && matches!(self.harness.as_str(), "pi" | "opencode")
            && valid_account(&self.profile_name)
            && valid_account(&self.pins.usage_source)
            && !self.pins.native_profile_id.is_nil()
            && !self.pins.native_revision.is_nil()
            && !self.pins.source_profile_id.is_nil()
            && !self.pins.source_binding_revision.is_nil()
            && self.pins.account_revision > 0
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

/// Допуск пары для последующих этапов. `Fresh` означает лишь текущее
/// допустимое показание точной одобренной пары; это не допуск на оплату.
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

#[derive(Clone, Debug, sqlx::FromRow)]
struct GenerationRow {
    harness: String,
    profile_name: String,
    generation: i64,
    state: String,
    restore_generation: Uuid,
    native_profile_id: Uuid,
    native_revision: Uuid,
    usage_source: String,
    source_profile_id: Uuid,
    source_binding_revision: Uuid,
    account_revision: i64,
}

impl GenerationRow {
    fn pins(&self) -> IdentityPins {
        IdentityPins {
            native_profile_id: self.native_profile_id,
            native_revision: self.native_revision,
            usage_source: self.usage_source.clone(),
            source_profile_id: self.source_profile_id,
            source_binding_revision: self.source_binding_revision,
            account_revision: self.account_revision,
        }
    }

    fn matches_pins(&self, pins: &IdentityPins) -> bool {
        self.native_profile_id == pins.native_profile_id
            && self.native_revision == pins.native_revision
            && self.usage_source == pins.usage_source
            && self.source_profile_id == pins.source_profile_id
            && self.source_binding_revision == pins.source_binding_revision
            && self.account_revision == pins.account_revision
    }

    fn matches_candidate(&self, candidate: &NativeCatalogCandidate) -> bool {
        self.state == "ready" && self.pins().matches_candidate(candidate)
    }

    fn matches_binding(&self, binding: &PairBinding) -> bool {
        self.state == "ready"
            && self.restore_generation == binding.restore
            && self.harness == binding.harness
            && self.profile_name == binding.profile_name
            && self.matches_pins(&binding.pins)
    }
}

#[derive(Clone, Debug, sqlx::FromRow)]
struct ApprovalRow {
    request_id: Uuid,
    owner_id: Uuid,
    machine_id: Uuid,
    control_id: Uuid,
    control_incarnation: Uuid,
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
    fn pins(&self) -> IdentityPins {
        IdentityPins {
            native_profile_id: self.native_profile_id,
            native_revision: self.native_revision,
            usage_source: self.usage_source.clone(),
            source_profile_id: self.source_profile_id,
            source_binding_revision: self.source_binding_revision,
            account_revision: self.account_revision,
        }
    }

    fn matches_binding(&self, binding: &PairBinding) -> bool {
        self.owner_id == binding.owner
            && self.machine_id == binding.machine
            && self.control_id == binding.control
            && self.control_incarnation == binding.control_incarnation
            && self.restore_generation == binding.restore
            && self.harness == binding.harness
            && self.profile_name == binding.profile_name
            && self.pins() == binding.pins
            && self.pair_generation == binding.pair_generation
    }

    fn matches_live_binding(&self, binding: &PairBinding) -> bool {
        self.owner_id == binding.owner
            && self.machine_id == binding.machine
            && self.restore_generation == binding.restore
            && self.harness == binding.harness
            && self.profile_name == binding.profile_name
            && self.pins() == binding.pins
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

enum DesiredEntry {
    Ready(IdentityPins),
    Uncertain(IdentityPins),
    Invalid,
}

fn valid_scope(scope: Scope) -> bool {
    !scope.owner.is_nil()
        && !scope.machine.is_nil()
        && !scope.control.is_nil()
        && !scope.restore.is_nil()
}

fn binding_from_candidate(
    scope: Scope,
    control_incarnation: Uuid,
    candidate: &NativeCatalogCandidate,
    pair_generation: i64,
) -> Option<PairBinding> {
    let binding = PairBinding {
        owner: scope.owner,
        machine: scope.machine,
        control: scope.control,
        control_incarnation,
        restore: scope.restore,
        harness: candidate.harness.clone(),
        profile_name: candidate.profile_name.clone(),
        pins: IdentityPins {
            native_profile_id: candidate.native_profile_id,
            native_revision: candidate.native_revision,
            usage_source: candidate.usage_source.clone(),
            source_profile_id: candidate.source_profile_id,
            source_binding_revision: candidate.source_binding_revision,
            account_revision: candidate.account_revision,
        },
        pair_generation,
    };
    binding.validate().then_some(binding)
}

async fn resolve_live_candidate_with_incarnation(
    conn: &mut PgConnection,
    registry: &Registry,
    scope: Scope,
    profile: &str,
) -> Result<Option<(NativeCatalogCandidate, Uuid)>, sqlx::Error> {
    if !valid_scope(scope) || !valid_account(profile) {
        return Ok(None);
    }
    go_declarations::resolve_native_candidate_with_incarnation_in_tx(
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

async fn validate_live_preview(
    conn: &mut PgConnection,
    registry: &Registry,
    binding: &PairBinding,
) -> Result<bool, sqlx::Error> {
    let Some((candidate, incarnation)) = resolve_live_candidate_with_incarnation(
        conn,
        registry,
        binding.scope(),
        &binding.profile_name,
    )
    .await?
    else {
        return Ok(false);
    };
    Ok(binding_from_candidate(
        binding.scope(),
        incarnation,
        &candidate,
        binding.pair_generation,
    )
    .is_some_and(|live| live == *binding))
}

fn generation_columns() -> &'static str {
    "harness, profile_name, generation, state, restore_generation, native_profile_id,
     native_revision, usage_source, source_profile_id, source_binding_revision, account_revision"
}

async fn load_generation(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    harness: &str,
    profile_name: &str,
    for_update: bool,
) -> Result<Option<GenerationRow>, sqlx::Error> {
    let columns = generation_columns();
    let sql = if for_update {
        format!(
            "select {columns} from go_native_pair_generations
              where owner_id=$1 and machine_id=$2 and harness=$3 and profile_name=$4 for update"
        )
    } else {
        format!(
            "select {columns} from go_native_pair_generations
              where owner_id=$1 and machine_id=$2 and harness=$3 and profile_name=$4"
        )
    };
    sqlx::query_as::<_, GenerationRow>(sqlx::AssertSqlSafe(sql))
        .bind(owner_id)
        .bind(machine_id)
        .bind(harness)
        .bind(profile_name)
        .fetch_optional(&mut *conn)
        .await
}

async fn load_generations_for_update(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
) -> Result<BTreeMap<(String, String), GenerationRow>, sqlx::Error> {
    let columns = generation_columns();
    let sql = format!(
        "select {columns} from go_native_pair_generations
          where owner_id=$1 and machine_id=$2 order by harness, profile_name for update"
    );
    let rows = sqlx::query_as::<_, GenerationRow>(sqlx::AssertSqlSafe(sql))
        .bind(owner_id)
        .bind(machine_id)
        .fetch_all(&mut *conn)
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| ((row.harness.clone(), row.profile_name.clone()), row))
        .collect())
}

async fn insert_generation(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    key: &(String, String),
    row: &GenerationRow,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into go_native_pair_generations
           (owner_id, machine_id, harness, profile_name, generation, state,
            restore_generation, native_profile_id, native_revision, usage_source,
            source_profile_id, source_binding_revision, account_revision, updated_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
    )
    .bind(owner_id)
    .bind(machine_id)
    .bind(&key.0)
    .bind(&key.1)
    .bind(row.generation)
    .bind(&row.state)
    .bind(row.restore_generation)
    .bind(row.native_profile_id)
    .bind(row.native_revision)
    .bind(&row.usage_source)
    .bind(row.source_profile_id)
    .bind(row.source_binding_revision)
    .bind(row.account_revision)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn update_generation(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    key: &(String, String),
    row: &GenerationRow,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update go_native_pair_generations
            set generation=$5, state=$6, restore_generation=$7,
                native_profile_id=$8, native_revision=$9, usage_source=$10,
                source_profile_id=$11, source_binding_revision=$12,
                account_revision=$13, updated_at=$14
          where owner_id=$1 and machine_id=$2 and harness=$3 and profile_name=$4",
    )
    .bind(owner_id)
    .bind(machine_id)
    .bind(&key.0)
    .bind(&key.1)
    .bind(row.generation)
    .bind(&row.state)
    .bind(row.restore_generation)
    .bind(row.native_profile_id)
    .bind(row.native_revision)
    .bind(&row.usage_source)
    .bind(row.source_profile_id)
    .bind(row.source_binding_revision)
    .bind(row.account_revision)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn load_approval_by_request(
    conn: &mut PgConnection,
    request_id: Uuid,
) -> Result<Option<ApprovalRow>, sqlx::Error> {
    sqlx::query_as::<_, ApprovalRow>(
        "select request_id, owner_id, machine_id, control_id, control_incarnation,
                restore_generation, harness, profile_name, native_profile_id,
                native_revision, usage_source, source_profile_id,
                source_binding_revision, account_revision, pair_generation, attempt_floor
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
        "select request_id, owner_id, machine_id, control_id, control_incarnation,
                restore_generation, harness, profile_name, native_profile_id,
                native_revision, usage_source, source_profile_id,
                source_binding_revision, account_revision, pair_generation, attempt_floor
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

pub(crate) async fn lock_machine_in_tx(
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

fn pins_from_entry(
    entry: &GoNativeCatalogEntry,
    sources: &BTreeMap<&str, &EffectiveNativeSource>,
) -> Option<IdentityPins> {
    if !canonical_uuid(&entry.native_profile_id) || !canonical_uuid(&entry.native_revision) {
        return None;
    }
    let native_profile_id = Uuid::parse_str(&entry.native_profile_id).ok()?;
    let native_revision = Uuid::parse_str(&entry.native_revision).ok()?;
    if native_profile_id.is_nil() || native_revision.is_nil() {
        return None;
    }
    let source = sources.get(entry.usage_source.as_str())?;
    if source.profile_id.is_nil()
        || source.binding_revision.is_nil()
        || source.account_revision <= 0
    {
        return None;
    }
    Some(IdentityPins {
        native_profile_id,
        native_revision,
        usage_source: entry.usage_source.clone(),
        source_profile_id: source.profile_id,
        source_binding_revision: source.binding_revision,
        account_revision: source.account_revision,
    })
}

fn desired_entry(
    entry: &GoNativeCatalogEntry,
    sources: &BTreeMap<&str, &EffectiveNativeSource>,
) -> DesiredEntry {
    let state = GoCatalogState::try_from(entry.catalog_state).ok();
    let Some(pins) = pins_from_entry(entry, sources) else {
        return DesiredEntry::Invalid;
    };
    let source_ready = sources
        .get(pins.usage_source.as_str())
        .is_some_and(|source| source.source_state == SourceState::Ready);
    if !source_ready {
        return DesiredEntry::Invalid;
    }
    match state {
        Some(GoCatalogState::Ready) => DesiredEntry::Ready(pins),
        Some(GoCatalogState::Uncertain) => DesiredEntry::Uncertain(pins),
        _ => DesiredEntry::Invalid,
    }
}

fn source_matches_row(
    row: &GenerationRow,
    sources: &BTreeMap<&str, &EffectiveNativeSource>,
) -> bool {
    sources
        .get(row.usage_source.as_str())
        .is_some_and(|source| {
            source.source_state == SourceState::Ready
                && source.profile_id == row.source_profile_id
                && source.binding_revision == row.source_binding_revision
                && source.account_revision == row.account_revision
        })
}

/// Единое правило для недоступного нативного доказательства: явное ожидание
/// профиля (`pending_profiles`) и отсутствие необязательного поля каталога
/// приостанавливают пару только при живом готовом v1-источнике с прежними
/// закреплениями. Иначе потеря или смена источника сразу отзывает пару, даже
/// если она уже ждала; повтор того же перехода идемпотентен.
fn apply_unavailable_observation(
    row: &mut GenerationRow,
    sources: &BTreeMap<&str, &EffectiveNativeSource>,
) -> (bool, bool) {
    if source_matches_row(row, sources) {
        if row.state == "ready" {
            row.state = "uncertain".to_owned();
            (true, false)
        } else {
            (false, false)
        }
    } else if row.state != "invalid" {
        row.generation += 1;
        row.state = "invalid".to_owned();
        (true, true)
    } else {
        (false, false)
    }
}

/// Наблюдать отчёт в транзакции его фиксации и обновить поколения/отзывы.
///
/// Явный снимок — полная замена: имена из `pending_profiles` лишь подвешивают
/// прежнее согласие (без нового поколения), остальные отсутствующие записи
/// отзываются. Отсутствие необязательного поля при неизменных v1-источниках
/// подвешивает пару; несовпадение/пропажа источника, явная пустая замена,
/// Stale/Missing/Unsupported и смена личности отзывают её. Временное состояние
/// `Uncertain` с теми же закреплениями подвешивает пару. `disable` лишь двигает
/// поколение отзыва, поэтому тот же отчёт не оживляет запрет.
pub(crate) async fn reconcile_pairs_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    restore_generation: Uuid,
    native_catalog: Option<&GoNativeCatalog>,
    effective_sources: &[EffectiveNativeSource],
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    if owner_id.is_nil() || machine_id.is_nil() || restore_generation.is_nil() {
        return Ok(());
    }
    let native_catalog = native_catalog
        .filter(|catalog| canterlot_proto::go_native_catalog::valid_native_catalog(catalog));
    let mut sources: BTreeMap<&str, &EffectiveNativeSource> = BTreeMap::new();
    for source in effective_sources {
        sources.insert(source.account.as_str(), source);
    }
    let mut existing = load_generations_for_update(&mut *conn, owner_id, machine_id).await?;

    if let Some(catalog) = native_catalog {
        let pending_names: BTreeSet<&str> = catalog
            .pending_profiles
            .iter()
            .map(String::as_str)
            .collect();
        let mut desired: BTreeMap<(String, String), DesiredEntry> = BTreeMap::new();
        for entry in &catalog.entries {
            desired.insert(
                (entry.harness.clone(), entry.profile_name.clone()),
                desired_entry(entry, &sources),
            );
        }
        let mut keys: BTreeSet<(String, String)> = existing.keys().cloned().collect();
        keys.extend(desired.keys().cloned());
        for key in keys {
            let (harness, profile_name) = key.clone();
            let mut row = existing.remove(&key);
            let existed = row.is_some();
            let mut changed = false;
            let mut revoke = false;
            let mut inserted = false;
            if let Some(current) = row.as_mut()
                && current.restore_generation != restore_generation
            {
                current.generation += 1;
                current.state = "invalid".to_owned();
                current.restore_generation = restore_generation;
                changed = true;
                revoke = true;
            }
            if let Some(entry) = desired.get(&key) {
                match entry {
                    DesiredEntry::Ready(pins) | DesiredEntry::Uncertain(pins) => {
                        let target_state = match entry {
                            DesiredEntry::Ready(_) => "ready",
                            DesiredEntry::Uncertain(_) => "uncertain",
                            DesiredEntry::Invalid => unreachable!(),
                        };
                        match row.as_mut() {
                            None => {
                                row = Some(GenerationRow {
                                    harness: harness.clone(),
                                    profile_name: profile_name.clone(),
                                    generation: 1,
                                    state: target_state.to_owned(),
                                    restore_generation,
                                    native_profile_id: pins.native_profile_id,
                                    native_revision: pins.native_revision,
                                    usage_source: pins.usage_source.clone(),
                                    source_profile_id: pins.source_profile_id,
                                    source_binding_revision: pins.source_binding_revision,
                                    account_revision: pins.account_revision,
                                });
                                inserted = true;
                            }
                            Some(current) => {
                                if !current.matches_pins(pins) {
                                    current.generation += 1;
                                    current.restore_generation = restore_generation;
                                    current.native_profile_id = pins.native_profile_id;
                                    current.native_revision = pins.native_revision;
                                    current.usage_source = pins.usage_source.clone();
                                    current.source_profile_id = pins.source_profile_id;
                                    current.source_binding_revision = pins.source_binding_revision;
                                    current.account_revision = pins.account_revision;
                                    current.state = target_state.to_owned();
                                    changed = true;
                                    revoke = true;
                                } else {
                                    if current.restore_generation != restore_generation {
                                        current.restore_generation = restore_generation;
                                        changed = true;
                                    }
                                    if current.state != target_state {
                                        current.state = target_state.to_owned();
                                        changed = true;
                                    }
                                }
                            }
                        }
                    }
                    DesiredEntry::Invalid => {
                        if let Some(current) = row.as_mut()
                            && current.state != "invalid"
                        {
                            current.generation += 1;
                            current.state = "invalid".to_owned();
                            changed = true;
                            revoke = true;
                        }
                    }
                }
            } else if pending_names.contains(profile_name.as_str()) {
                if let Some(current) = row.as_mut() {
                    let (row_changed, row_revoke) =
                        apply_unavailable_observation(current, &sources);
                    changed |= row_changed;
                    revoke |= row_revoke;
                }
            } else if let Some(current) = row.as_mut()
                && current.state != "invalid"
            {
                current.generation += 1;
                current.state = "invalid".to_owned();
                changed = true;
                revoke = true;
            }
            if let Some(current) = row.as_ref() {
                if inserted {
                    insert_generation(&mut *conn, owner_id, machine_id, &key, current, now).await?;
                } else if existed && changed {
                    update_generation(&mut *conn, owner_id, machine_id, &key, current, now).await?;
                }
            }
            if revoke {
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
        }
    } else {
        for (key, mut row) in existing {
            let mut changed = false;
            let mut revoke = false;
            if row.restore_generation != restore_generation {
                row.generation += 1;
                row.state = "invalid".to_owned();
                row.restore_generation = restore_generation;
                changed = true;
                revoke = true;
            }
            let (row_changed, row_revoke) = apply_unavailable_observation(&mut row, &sources);
            changed |= row_changed;
            revoke |= row_revoke;
            if changed {
                update_generation(&mut *conn, owner_id, machine_id, &key, &row, now).await?;
            }
            if revoke {
                revoke_active_approvals(&mut *conn, owner_id, machine_id, &key.0, &key.1, now)
                    .await?;
            }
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
    preview_in_tx(&mut conn, registry, scope, profile).await
}

async fn preview_in_tx(
    conn: &mut PgConnection,
    registry: &Registry,
    scope: Scope,
    profile: &str,
) -> Result<Option<Preview>, ApprovalError> {
    let Some((candidate, incarnation)) =
        resolve_live_candidate_with_incarnation(conn, registry, scope, profile).await?
    else {
        return Ok(None);
    };
    if candidate.profile_name != profile {
        return Ok(None);
    }
    let Some(row) = load_generation(
        conn,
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
    if !row.matches_candidate(&candidate) || row.restore_generation != scope.restore {
        return Ok(None);
    }
    let Some(binding) = binding_from_candidate(scope, incarnation, &candidate, row.generation)
    else {
        return Ok(None);
    };
    Ok(Some(Preview { binding }))
}

/// Для восстановленной пары первый именованный замер нужен до одобрения.
/// Другие подтверждения, в том числе на схеме до 0246, не меняют условий.
async fn recovery_measured(
    conn: &mut PgConnection,
    binding: &PairBinding,
    limits: &crate::config::LimitsConfig,
) -> Result<bool, sqlx::Error> {
    let owner = binding.owner;
    let account = &binding.pins.usage_source;
    let recovered: bool = sqlx::query_scalar(
        "select exists(select from quota_pair_lifecycle l join go_confirmed_source_pins p
          using (owner_id,account,activation_epoch,confirmation_id)
          where l.owner_id=$1 and l.account=$2 and l.mode='named'
            and to_jsonb(p)->>'recovery_trial_id' is not null)",
    )
    .bind(owner)
    .bind(account)
    .fetch_one(&mut *conn)
    .await?;
    if !recovered {
        return Ok(true);
    }
    let now = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *conn)
        .await?;
    let Ok(current) = crate::quota_lifecycle::current_go_snapshot_in_tx(
        conn,
        owner,
        account,
        now,
        crate::quota_lifecycle::snapshot_max_age(limits),
    )
    .await?
    else {
        return Ok(false);
    };
    Ok(current.state.outstanding.is_none()
        && current.snapshot.connection_id == binding.control
        && snapshot_matches_binding(&current, binding.scope(), binding)
        && crate::go_usage::has_current_named_provenance_in_tx(
            conn,
            owner,
            account,
            current.snapshot.attempt,
        )
        .await?)
}

/// Зафиксировать явное решение владельца по представленной паре.
pub async fn confirm(
    pool: &PgPool,
    registry: &Registry,
    owner: Uuid,
    preview: &Preview,
    request_id: Uuid,
) -> Result<Outcome, ApprovalError> {
    let mut tx = crate::db::begin(pool).await?;
    let result = confirm_in_tx(
        &mut tx,
        registry,
        owner,
        preview,
        request_id,
        &crate::config::LimitsConfig::default(),
    )
    .await?;
    if result != Outcome::Rejected {
        tx.commit().await?;
    }
    Ok(result)
}

async fn confirm_in_tx(
    conn: &mut PgConnection,
    registry: &Registry,
    owner: Uuid,
    preview: &Preview,
    request_id: Uuid,
    limits: &crate::config::LimitsConfig,
) -> Result<Outcome, ApprovalError> {
    if owner.is_nil()
        || request_id.is_nil()
        || !preview.binding.validate()
        || preview.binding.owner != owner
    {
        return Ok(Outcome::Rejected);
    }
    crate::conversations::lock_owner(conn, owner).await?;
    if let Some(existing) = load_approval_by_request(conn, request_id).await? {
        if existing.matches_binding(&preview.binding) {
            let receipt = existing.receipt()?;
            return Ok(Outcome::Replay(receipt));
        }
        return Ok(Outcome::Rejected);
    }
    if !lock_machine_in_tx(conn, owner, preview.binding.machine).await? {
        return Ok(Outcome::Rejected);
    }
    let Some(row) = load_generation(
        conn,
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
    if !validate_live_preview(conn, registry, &preview.binding).await? {
        return Ok(Outcome::Rejected);
    }

    crate::go_usage::lock_poll_pair_in_tx(conn, owner, &preview.binding.pins.usage_source).await?;
    if !recovery_measured(conn, &preview.binding, limits).await? {
        return Ok(Outcome::Rejected);
    }
    let attempt_floor = match crate::go_usage::load_poll_state_in_tx(
        conn,
        owner,
        &preview.binding.pins.usage_source,
    )
    .await?
    {
        Some(state) => state.latest_attempt,
        None => 0,
    };
    // После ожидания замка пары и чтения попытки заново сверяем живое
    // воплощение, поколение и все закрепления до первого изменения состояния.
    let Some(row_after) = load_generation(
        conn,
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
    if row_after.generation != preview.binding.pair_generation
        || !row_after.matches_binding(&preview.binding)
        || !validate_live_preview(conn, registry, &preview.binding).await?
    {
        return Ok(Outcome::Rejected);
    }
    let floor = i64::try_from(attempt_floor)
        .map_err(|_| sqlx::Error::Protocol("poll attempt out of range".to_owned()))?;
    let now = transaction_now_in_tx(conn).await?;
    revoke_active_approvals(
        conn,
        owner,
        preview.binding.machine,
        &preview.binding.harness,
        &preview.binding.profile_name,
        now,
    )
    .await?;
    sqlx::query(
        "insert into go_native_owner_approvals
           (request_id, owner_id, machine_id, control_id, control_incarnation,
            restore_generation, harness, profile_name, native_profile_id, native_revision,
            usage_source, source_profile_id, source_binding_revision, account_revision,
            pair_generation, attempt_floor, state)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, 'active')",
    )
    .bind(request_id)
    .bind(owner)
    .bind(preview.binding.machine)
    .bind(preview.binding.control)
    .bind(preview.binding.control_incarnation)
    .bind(preview.binding.restore)
    .bind(&preview.binding.harness)
    .bind(&preview.binding.profile_name)
    .bind(preview.binding.pins.native_profile_id)
    .bind(preview.binding.pins.native_revision)
    .bind(&preview.binding.pins.usage_source)
    .bind(preview.binding.pins.source_profile_id)
    .bind(preview.binding.pins.source_binding_revision)
    .bind(preview.binding.pins.account_revision)
    .bind(preview.binding.pair_generation)
    .bind(floor)
    .execute(&mut *conn)
    .await?;
    Ok(Outcome::Applied(ApprovalReceipt {
        request_id,
        attempt_floor,
    }))
}

fn snapshot_matches_binding(
    current: &crate::quota_lifecycle::CurrentGoSnapshot,
    scope: Scope,
    binding: &PairBinding,
) -> bool {
    let Some(source) = current.state.source else {
        return false;
    };
    let snapshot = &current.snapshot;
    snapshot.owner_id == scope.owner
        && snapshot.pair.account == binding.pins.usage_source
        && snapshot.pair.subscription == crate::quota_lifecycle::GO_SUBSCRIPTION
        && snapshot.machine_id == scope.machine
        && snapshot.profile_id == binding.pins.source_profile_id
        && snapshot.binding_revision == binding.pins.source_binding_revision
        && snapshot.restore_generation == scope.restore
        && source.machine_id == scope.machine
        && source.profile_id == binding.pins.source_profile_id
        && source.binding_revision == binding.pins.source_binding_revision
}

async fn approved_pair_in_tx(
    conn: &mut PgConnection,
    registry: &Registry,
    scope: Scope,
    profile: &str,
) -> Result<Option<(PairBinding, ApprovalReceipt)>, ApprovalError> {
    let Some((candidate, incarnation)) =
        resolve_live_candidate_with_incarnation(&mut *conn, registry, scope, profile).await?
    else {
        return Ok(None);
    };
    if candidate.profile_name != profile {
        return Ok(None);
    }
    let Some(row) = load_generation(
        &mut *conn,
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
    if !row.matches_candidate(&candidate) || row.restore_generation != scope.restore {
        return Ok(None);
    }
    let Some(binding) = binding_from_candidate(scope, incarnation, &candidate, row.generation)
    else {
        return Ok(None);
    };
    let Some(approval) = load_active_approval(
        &mut *conn,
        scope.owner,
        scope.machine,
        &binding.harness,
        &binding.profile_name,
    )
    .await?
    else {
        return Ok(None);
    };
    if !approval.matches_live_binding(&binding) {
        return Ok(None);
    }
    let receipt = approval.receipt()?;
    Ok(Some((binding, receipt)))
}

async fn eligibility_in_tx(
    conn: &mut PgConnection,
    registry: &Registry,
    scope: Scope,
    profile: &str,
    limits: &crate::config::LimitsConfig,
) -> Result<Eligibility, ApprovalError> {
    let Some((binding, receipt)) = approved_pair_in_tx(conn, registry, scope, profile).await?
    else {
        return Ok(Eligibility::Unapproved);
    };
    let now = transaction_now_in_tx(&mut *conn).await?;
    let snapshot = crate::quota_lifecycle::current_go_snapshot_in_tx(
        &mut *conn,
        scope.owner,
        &binding.pins.usage_source,
        now,
        crate::quota_lifecycle::snapshot_max_age(limits),
    )
    .await?;
    // Повторная сверка живого доказательства в том же снимке базы не даёт
    // смешать старые SQL-закрепления с новым отчётом или отзывом.
    if !validate_live_preview(&mut *conn, registry, &binding).await? {
        return Ok(Eligibility::Unapproved);
    }
    let fresh = match snapshot {
        Ok(current) => {
            current.snapshot.attempt > receipt.attempt_floor
                && snapshot_matches_binding(&current, scope, &binding)
        }
        Err(_) => false,
    };
    Ok(if fresh {
        Eligibility::Fresh(receipt)
    } else {
        Eligibility::AwaitingFreshPoll(receipt)
    })
}

/// Прочитать текущий допуск пары без побочных действий.
pub async fn eligibility(
    pool: &PgPool,
    registry: &Registry,
    scope: Scope,
    profile: &str,
) -> Result<Eligibility, ApprovalError> {
    let limits = crate::config::LimitsConfig::default();
    eligibility_with_limits(pool, registry, scope, profile, &limits).await
}

/// Прочитать допуск с явными ограничениями свежести. Возраст замера ограничен
/// меньшим из `stale_after` и пяти минут; чтение идёт одним согласованным
/// снимком без блокировок и побочных действий.
pub async fn eligibility_with_limits(
    pool: &PgPool,
    registry: &Registry,
    scope: Scope,
    profile: &str,
    limits: &crate::config::LimitsConfig,
) -> Result<Eligibility, ApprovalError> {
    if !valid_scope(scope) || !valid_account(profile) {
        return Ok(Eligibility::Unapproved);
    }
    let mut tx =
        crate::db::begin_with(pool, "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await?;
    let result = eligibility_in_tx(&mut tx, registry, scope, profile, limits).await?;
    tx.commit().await?;
    Ok(result)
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
    let mut tx = crate::db::begin(pool).await?;
    crate::conversations::lock_owner(&mut tx, scope.owner).await?;
    if !lock_machine_in_tx(&mut tx, scope.owner, scope.machine).await? {
        return Ok(false);
    }
    let Some((candidate, _)) =
        resolve_live_candidate_with_incarnation(&mut tx, registry, scope, profile).await?
    else {
        return Ok(false);
    };
    if candidate.profile_name != profile {
        return Ok(false);
    }
    let Some(row) = load_generation(
        &mut tx,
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
    if !row.matches_candidate(&candidate) || row.restore_generation != scope.restore {
        return Ok(false);
    }
    let disabled = disable_locked(&mut tx, scope.owner, scope.machine, &row).await?;
    tx.commit().await?;
    Ok(disabled)
}

/// Восстановление требует отдельного решения на новом поколении.
/// Замки машины и поколения взяты до замка пары.
pub(crate) async fn retire_recovered_generation(
    conn: &mut PgConnection,
    owner: Uuid,
    machine: Uuid,
    account: &str,
) -> Result<bool, ApprovalError> {
    let rows = load_generations_for_update(conn, owner, machine).await?;
    let Some(row) = rows.values().find(|r| r.usage_source == account) else {
        return Ok(false);
    };
    disable_locked(conn, owner, machine, row).await
}

/// Вызывающий уже сверил цель под замками владельца, машины и поколения.
/// Отзыв сохранённого решения не требует живого соединения.
async fn disable_locked(
    conn: &mut PgConnection,
    owner: Uuid,
    machine: Uuid,
    row: &GenerationRow,
) -> Result<bool, ApprovalError> {
    let now = transaction_now_in_tx(conn).await?;
    let changed = sqlx::query(
        "update go_native_pair_generations
            set generation=generation+1, updated_at=$5
          where owner_id=$1 and machine_id=$2 and harness=$3 and profile_name=$4",
    )
    .bind(owner)
    .bind(machine)
    .bind(&row.harness)
    .bind(&row.profile_name)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    if changed.rows_affected() != 1 {
        return Ok(false);
    }
    revoke_active_approvals(conn, owner, machine, &row.harness, &row.profile_name, now).await?;
    Ok(true)
}

#[cfg(test)]
mod tests;
