//! Объявления именованных профилей OpenCode Go.
//!
//! Хаб хранит отдельно источник (кто может опрашивать) и точные доступные
//! запуски (машина, харнесс, аккаунт, профиль, ревизия, модели). Объявления не
//! дают прав на переключение источника квоты или согласие владельца; они лишь
//! называют проверенное состояние машины для последующего выбора и выдачи.

use std::collections::BTreeMap;

use canterlot_proto::go_declarations::valid_declarations;
use canterlot_proto::limits::valid_account;
use canterlot_proto::worker::v1::{GoCatalogState, GoDeclarations, GoNativeCatalog, GoSourceState};
use chrono::{DateTime, Utc};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::session::Registry;

/// Закрытое состояние источника для опроса: только `ready` пускает опрос.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceState {
    Ready,
    Missing,
    Changed,
    Linked,
    Overpermissive,
    Invalid,
}

impl SourceState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Missing => "missing",
            Self::Changed => "changed",
            Self::Linked => "linked",
            Self::Overpermissive => "overpermissive",
            Self::Invalid => "invalid",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "ready" => Some(Self::Ready),
            "missing" => Some(Self::Missing),
            "changed" => Some(Self::Changed),
            "linked" => Some(Self::Linked),
            "overpermissive" => Some(Self::Overpermissive),
            "invalid" => Some(Self::Invalid),
            _ => None,
        }
    }

    fn from_wire(value: i32) -> Option<Self> {
        match GoSourceState::try_from(value).ok()? {
            GoSourceState::Unspecified => None,
            GoSourceState::Ready => Some(Self::Ready),
            GoSourceState::Missing => Some(Self::Missing),
            GoSourceState::Changed => Some(Self::Changed),
            GoSourceState::Linked => Some(Self::Linked),
            GoSourceState::Overpermissive => Some(Self::Overpermissive),
            GoSourceState::Invalid => Some(Self::Invalid),
        }
    }
}

/// Закрытое состояние доказанного каталога запуска: только `ready` с непустым
/// точным списком моделей разрешает выдачу.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatalogState {
    Ready,
    Missing,
    Stale,
    Uncertain,
    Unsupported,
}

impl CatalogState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Missing => "missing",
            Self::Stale => "stale",
            Self::Uncertain => "uncertain",
            Self::Unsupported => "unsupported",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "ready" => Some(Self::Ready),
            "missing" => Some(Self::Missing),
            "stale" => Some(Self::Stale),
            "uncertain" => Some(Self::Uncertain),
            "unsupported" => Some(Self::Unsupported),
            _ => None,
        }
    }

    fn from_wire(value: i32) -> Option<Self> {
        use canterlot_proto::worker::v1::GoCatalogState as Wire;
        match Wire::try_from(value).ok()? {
            Wire::Unspecified => None,
            Wire::Ready => Some(Self::Ready),
            Wire::Missing => Some(Self::Missing),
            Wire::Stale => Some(Self::Stale),
            Wire::Uncertain => Some(Self::Uncertain),
            Wire::Unsupported => Some(Self::Unsupported),
        }
    }
}

/// Текущее объявление источника вместе с ревизией аккаунта и контекстом отчёта.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoSourceDeclaration {
    pub machine_id: Uuid,
    pub account: String,
    pub profile_id: Uuid,
    pub binding_revision: Uuid,
    pub source_state: SourceState,
    pub account_revision: i64,
    pub connection_id: Uuid,
    pub restore_generation: Uuid,
    pub reported_at: DateTime<Utc>,
}

/// Точные уровни усилий и собственный уровень по умолчанию одной модели
/// проверенного объявления конкретного профиля и харнесса.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoLaunchModel {
    pub model: String,
    pub efforts: Vec<String>,
    pub default_effort: String,
}

/// Точный доступный запуск: модель не отделена от профиля, харнесса и ревизии.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoLaunchSet {
    pub machine_id: Uuid,
    pub harness: String,
    pub account: String,
    pub profile_id: Uuid,
    pub binding_revision: Uuid,
    pub account_revision: i64,
    pub catalog_generation: i64,
    pub catalog_state: CatalogState,
    pub models: Vec<String>,
    pub model_details: Vec<GoLaunchModel>,
    pub connection_id: Uuid,
    pub restore_generation: Uuid,
    pub reported_at: DateTime<Utc>,
}

impl GoLaunchSet {
    pub fn model_detail(&self, model: &str) -> Option<&GoLaunchModel> {
        self.model_details
            .iter()
            .find(|detail| detail.model == model)
    }
}

/// Укороченный ответ «кто может опрашивать»: без харнессов и моделей.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoPollSource {
    pub machine_id: Uuid,
    pub account: String,
    pub profile_id: Uuid,
    pub binding_revision: Uuid,
    pub account_revision: i64,
}

/// Итог применения поля объявлений в транзакции отчёта машины.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeclarationOutcome {
    Applied { sources: usize, launches: usize },
    Cleared,
    Unsupported,
    Invalid,
    DiscardedStale,
}

#[derive(Clone)]
struct NewSource {
    account: String,
    profile_id: Uuid,
    binding_revision: Uuid,
    state: SourceState,
}

#[derive(Clone)]
struct NewLaunch {
    harness: String,
    account: String,
    profile_id: Uuid,
    binding_revision: Uuid,
    state: CatalogState,
    models: Vec<String>,
    model_details: Vec<GoLaunchModel>,
}

type SourceMap = BTreeMap<String, NewSource>;
type LaunchMap = BTreeMap<(String, String), NewLaunch>;

struct PreviousLaunch {
    profile_id: Uuid,
    binding_revision: Uuid,
    state: CatalogState,
    generation: i64,
    models: Vec<String>,
    model_details: Vec<GoLaunchModel>,
}

type SourceRow = (
    Uuid,
    String,
    Uuid,
    Uuid,
    String,
    i64,
    Uuid,
    Uuid,
    DateTime<Utc>,
);

fn parse_declarations(declarations: &GoDeclarations) -> Option<(SourceMap, LaunchMap)> {
    if !valid_declarations(declarations) {
        return None;
    }
    let mut sources = BTreeMap::new();
    for source in &declarations.sources {
        let state = SourceState::from_wire(source.source_state)?;
        let profile_id = Uuid::parse_str(&source.profile_id).ok()?;
        let binding_revision = Uuid::parse_str(&source.binding_revision).ok()?;
        sources.insert(
            source.account.clone(),
            NewSource {
                account: source.account.clone(),
                profile_id,
                binding_revision,
                state,
            },
        );
    }
    let mut launches = BTreeMap::new();
    for launch in &declarations.launches {
        let state = CatalogState::from_wire(launch.catalog_state)?;
        let profile_id = Uuid::parse_str(&launch.profile_id).ok()?;
        let binding_revision = Uuid::parse_str(&launch.binding_revision).ok()?;
        let mut models = launch.models.clone();
        if state == CatalogState::Ready {
            if models.is_empty() {
                return None;
            }
            models.sort();
            let mut model_details: Vec<GoLaunchModel> = launch
                .model_details
                .iter()
                .map(|detail| GoLaunchModel {
                    model: detail.model.clone(),
                    efforts: detail.efforts.clone(),
                    default_effort: detail.default_effort.clone(),
                })
                .collect();
            model_details.sort_by(|a, b| a.model.cmp(&b.model));
            if model_details.len() != models.len()
                || model_details
                    .iter()
                    .map(|detail| detail.model.as_str())
                    .ne(models.iter().map(String::as_str))
            {
                return None;
            }
            launches.insert(
                (launch.harness.clone(), launch.account.clone()),
                NewLaunch {
                    harness: launch.harness.clone(),
                    account: launch.account.clone(),
                    profile_id,
                    binding_revision,
                    state,
                    models,
                    model_details,
                },
            );
        } else if !models.is_empty() || !launch.model_details.is_empty() {
            return None;
        } else {
            launches.insert(
                (launch.harness.clone(), launch.account.clone()),
                NewLaunch {
                    harness: launch.harness.clone(),
                    account: launch.account.clone(),
                    profile_id,
                    binding_revision,
                    state,
                    models,
                    model_details: Vec::new(),
                },
            );
        }
    }
    Some((sources, launches))
}

async fn ensure_machine_owner(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
) -> Result<(), sqlx::Error> {
    let exists: bool =
        sqlx::query_scalar("select exists(select 1 from machines where id=$1 and owner_id=$2)")
            .bind(machine_id)
            .bind(owner_id)
            .fetch_one(&mut *conn)
            .await?;
    if exists {
        Ok(())
    } else {
        Err(sqlx::Error::Protocol(
            "unknown go declaration machine".into(),
        ))
    }
}

/// Текущее поколение восстановления установки: объявления другого поколения
/// не читаются и не принимаются.
pub async fn load_installation_restore_generation_in_tx(
    conn: &mut PgConnection,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar("select restore_generation from installation")
        .fetch_optional(&mut *conn)
        .await
}

async fn bump_account_revision(
    conn: &mut PgConnection,
    machine_id: Uuid,
    account: &str,
    now: DateTime<Utc>,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "insert into go_account_revisions(machine_id, account, revision, updated_at)
         values($1,$2,1,$3)
         on conflict (machine_id, account) do update
           set revision=go_account_revisions.revision+1, updated_at=$3
         returning revision",
    )
    .bind(machine_id)
    .bind(account)
    .bind(now)
    .fetch_one(&mut *conn)
    .await
}

async fn bump_catalog_generation(
    conn: &mut PgConnection,
    machine_id: Uuid,
    harness: &str,
    account: &str,
    now: DateTime<Utc>,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "insert into go_catalog_generations(machine_id, harness, account, generation, updated_at)
         values($1,$2,$3,1,$4)
         on conflict (machine_id, harness, account) do update
           set generation=go_catalog_generations.generation+1, updated_at=$4
         returning generation",
    )
    .bind(machine_id)
    .bind(harness)
    .bind(account)
    .bind(now)
    .fetch_one(&mut *conn)
    .await
}

async fn clear_declarations_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let sources: Vec<String> = sqlx::query_scalar(
        "select account from go_profile_sources where machine_id=$1 order by account",
    )
    .bind(machine_id)
    .fetch_all(&mut *conn)
    .await?;
    let launches: Vec<(String, String)> = sqlx::query_as(
        "select harness, account from go_launch_declarations where machine_id=$1 order by harness, account",
    )
    .bind(machine_id)
    .fetch_all(&mut *conn)
    .await?;
    for (harness, account) in &launches {
        bump_catalog_generation(&mut *conn, machine_id, harness, account, now).await?;
    }
    for account in &sources {
        bump_account_revision(&mut *conn, machine_id, account, now).await?;
    }
    sqlx::query("delete from go_launch_declarations where machine_id=$1")
        .bind(machine_id)
        .execute(&mut *conn)
        .await?;
    sqlx::query("delete from go_profile_sources where machine_id=$1")
        .bind(machine_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

async fn replace_declarations_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    connection_id: Uuid,
    restore_generation: Uuid,
    now: DateTime<Utc>,
    new_sources: BTreeMap<String, NewSource>,
    new_launches: BTreeMap<(String, String), NewLaunch>,
) -> Result<DeclarationOutcome, sqlx::Error> {
    let prev_sources: Vec<(String, Uuid, Uuid, String, i64)> = sqlx::query_as(
        "select account, profile_id, binding_revision, source_state, account_revision
           from go_profile_sources where machine_id=$1 order by account",
    )
    .bind(machine_id)
    .fetch_all(&mut *conn)
    .await?;
    let prev_sources: BTreeMap<String, (Uuid, Uuid, SourceState, i64)> = prev_sources
        .into_iter()
        .filter_map(|(account, profile, revision, state, account_revision)| {
            Some((
                account,
                (
                    profile,
                    revision,
                    SourceState::parse(&state)?,
                    account_revision,
                ),
            ))
        })
        .collect();
    let account_revisions: Vec<(String, i64)> = sqlx::query_as(
        "select account, revision from go_account_revisions where machine_id=$1 order by account",
    )
    .bind(machine_id)
    .fetch_all(&mut *conn)
    .await?;
    let account_revisions: BTreeMap<String, i64> = account_revisions.into_iter().collect();

    let prev_launch_rows: Vec<(String, String, Uuid, Uuid, String, i64)> = sqlx::query_as(
        "select harness, account, profile_id, binding_revision, catalog_state, catalog_generation
           from go_launch_declarations where machine_id=$1 order by harness, account",
    )
    .bind(machine_id)
    .fetch_all(&mut *conn)
    .await?;
    let model_rows: Vec<(String, String, String, Vec<String>, String)> = sqlx::query_as(
        "select harness, account, model, efforts, default_effort from go_launch_models
          where machine_id=$1
          order by harness, account, model",
    )
    .bind(machine_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut models_by_key: BTreeMap<(String, String), Vec<GoLaunchModel>> = BTreeMap::new();
    for (harness, account, model, efforts, default_effort) in model_rows {
        models_by_key
            .entry((harness, account))
            .or_default()
            .push(GoLaunchModel {
                model,
                efforts,
                default_effort,
            });
    }
    let prev_launches: BTreeMap<(String, String), PreviousLaunch> = prev_launch_rows
        .into_iter()
        .filter_map(|(harness, account, profile, revision, state, generation)| {
            let key = (harness, account);
            let model_details = models_by_key.remove(&key).unwrap_or_default();
            let models = model_details
                .iter()
                .map(|detail| detail.model.clone())
                .collect();
            Some((
                key,
                PreviousLaunch {
                    profile_id: profile,
                    binding_revision: revision,
                    state: CatalogState::parse(&state)?,
                    generation,
                    models,
                    model_details,
                },
            ))
        })
        .collect();
    let catalog_generations: Vec<(String, String, i64)> = sqlx::query_as(
        "select harness, account, generation from go_catalog_generations where machine_id=$1",
    )
    .bind(machine_id)
    .fetch_all(&mut *conn)
    .await?;
    let catalog_generations: BTreeMap<(String, String), i64> = catalog_generations
        .into_iter()
        .map(|(harness, account, generation)| ((harness, account), generation))
        .collect();

    // Сначала убрать исчезнувшие объявления: это освобождает уникальные имена
    // профилей и поднимает поколения удалённых ключей, не трогая соседние.
    for key in prev_launches
        .keys()
        .filter(|key| !new_launches.contains_key(*key))
    {
        bump_catalog_generation(&mut *conn, machine_id, &key.0, &key.1, now).await?;
    }
    for account in prev_sources
        .keys()
        .filter(|account| !new_sources.contains_key(*account))
    {
        bump_account_revision(&mut *conn, machine_id, account, now).await?;
    }
    sqlx::query(
        "delete from go_launch_declarations where machine_id=$1
           and not exists (
             select 1 from (select unnest($2::text[]) harness, unnest($3::text[]) account) keep
              where keep.harness=go_launch_declarations.harness
                and keep.account=go_launch_declarations.account
           )",
    )
    .bind(machine_id)
    .bind(new_launches.keys().map(|k| k.0.clone()).collect::<Vec<_>>())
    .bind(new_launches.keys().map(|k| k.1.clone()).collect::<Vec<_>>())
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "delete from go_profile_sources where machine_id=$1 and not (account = any($2::text[]))",
    )
    .bind(machine_id)
    .bind(new_sources.keys().cloned().collect::<Vec<_>>())
    .execute(&mut *conn)
    .await?;

    for source in new_sources.values() {
        let prev = prev_sources.get(&source.account);
        let current = account_revisions.get(&source.account).copied().unwrap_or(0);
        let keep = prev.is_some_and(|(profile, revision, _, account_revision)| {
            *profile == source.profile_id
                && *revision == source.binding_revision
                && *account_revision == current
                && current > 0
        });
        let revision = if keep {
            current
        } else {
            bump_account_revision(&mut *conn, machine_id, &source.account, now).await?
        };
        sqlx::query(
            "insert into go_profile_sources
               (machine_id, account, profile_id, binding_revision, source_state,
                account_revision, connection_id, restore_generation, reported_at)
             values($1,$2,$3,$4,$5,$6,$7,$8,$9)
             on conflict (machine_id, account) do update set
               profile_id=excluded.profile_id,
               binding_revision=excluded.binding_revision,
               source_state=excluded.source_state,
               account_revision=excluded.account_revision,
               connection_id=excluded.connection_id,
               restore_generation=excluded.restore_generation,
               reported_at=excluded.reported_at",
        )
        .bind(machine_id)
        .bind(&source.account)
        .bind(source.profile_id)
        .bind(source.binding_revision)
        .bind(source.state.as_str())
        .bind(revision)
        .bind(connection_id)
        .bind(restore_generation)
        .bind(now)
        .execute(&mut *conn)
        .await?;
    }

    for (key, launch) in &new_launches {
        let prev = prev_launches.get(key);
        let current = catalog_generations.get(key).copied().unwrap_or(0);
        let keep = prev.is_some_and(|previous| {
            previous.profile_id == launch.profile_id
                && previous.binding_revision == launch.binding_revision
                && previous.state == launch.state
                && previous.models == launch.models
                && previous.model_details == launch.model_details
                && previous.generation == current
                && current > 0
        });
        let generation = if keep {
            current
        } else {
            bump_catalog_generation(&mut *conn, machine_id, &key.0, &key.1, now).await?
        };
        sqlx::query(
            "insert into go_launch_declarations
               (machine_id, harness, account, profile_id, binding_revision, catalog_state,
                catalog_generation, connection_id, restore_generation, reported_at)
             values($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)
             on conflict (machine_id, harness, account) do update set
               profile_id=excluded.profile_id,
               binding_revision=excluded.binding_revision,
               catalog_state=excluded.catalog_state,
               catalog_generation=excluded.catalog_generation,
               connection_id=excluded.connection_id,
               restore_generation=excluded.restore_generation,
               reported_at=excluded.reported_at",
        )
        .bind(machine_id)
        .bind(&launch.harness)
        .bind(&launch.account)
        .bind(launch.profile_id)
        .bind(launch.binding_revision)
        .bind(launch.state.as_str())
        .bind(generation)
        .bind(connection_id)
        .bind(restore_generation)
        .bind(now)
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "delete from go_launch_models where machine_id=$1 and harness=$2 and account=$3",
        )
        .bind(machine_id)
        .bind(&launch.harness)
        .bind(&launch.account)
        .execute(&mut *conn)
        .await?;
        for detail in &launch.model_details {
            sqlx::query(
                "insert into go_launch_models
                   (machine_id, harness, account, model, efforts, default_effort)
                 values($1,$2,$3,$4,$5,$6)",
            )
            .bind(machine_id)
            .bind(&launch.harness)
            .bind(&launch.account)
            .bind(&detail.model)
            .bind(&detail.efforts)
            .bind(&detail.default_effort)
            .execute(&mut *conn)
            .await?;
        }
    }

    Ok(DeclarationOutcome::Applied {
        sources: new_sources.len(),
        launches: new_launches.len(),
    })
}

#[allow(clippy::too_many_arguments)]
pub async fn apply_report_declarations_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    connection_id: Uuid,
    restore_generation: Uuid,
    supported: bool,
    declarations: Option<&GoDeclarations>,
    now: DateTime<Utc>,
) -> Result<DeclarationOutcome, sqlx::Error> {
    ensure_machine_owner(&mut *conn, owner_id, machine_id).await?;
    let current_restore = load_installation_restore_generation_in_tx(&mut *conn).await?;
    if current_restore != Some(restore_generation) {
        return Ok(DeclarationOutcome::DiscardedStale);
    }
    if !supported {
        clear_declarations_in_tx(&mut *conn, machine_id, now).await?;
        return Ok(DeclarationOutcome::Unsupported);
    }
    let Some(declarations) = declarations else {
        clear_declarations_in_tx(&mut *conn, machine_id, now).await?;
        return Ok(DeclarationOutcome::Invalid);
    };
    let Some((sources, launches)) = parse_declarations(declarations) else {
        clear_declarations_in_tx(&mut *conn, machine_id, now).await?;
        return Ok(DeclarationOutcome::Invalid);
    };
    if sources.is_empty() && launches.is_empty() {
        clear_declarations_in_tx(&mut *conn, machine_id, now).await?;
        return Ok(DeclarationOutcome::Cleared);
    }
    replace_declarations_in_tx(
        &mut *conn,
        machine_id,
        connection_id,
        restore_generation,
        now,
        sources,
        launches,
    )
    .await
}

pub async fn load_poll_sources_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    connection_id: Uuid,
    restore_generation: Uuid,
) -> Result<Vec<GoPollSource>, sqlx::Error> {
    let rows: Vec<(Uuid, String, Uuid, Uuid, i64)> = sqlx::query_as(
        "select s.machine_id, s.account, s.profile_id, s.binding_revision, s.account_revision
           from go_profile_sources s
           join machines m on m.id=s.machine_id and m.owner_id=$1
           join go_account_revisions ar
             on ar.machine_id=s.machine_id and ar.account=s.account
            and ar.revision=s.account_revision
          where s.machine_id=$2 and s.connection_id=$3 and s.restore_generation=$4
            and s.restore_generation=(select restore_generation from installation)
            and s.source_state='ready'
          order by s.account",
    )
    .bind(owner_id)
    .bind(machine_id)
    .bind(connection_id)
    .bind(restore_generation)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(machine_id, account, profile_id, binding_revision, account_revision)| GoPollSource {
                machine_id,
                account,
                profile_id,
                binding_revision,
                account_revision,
            },
        )
        .collect())
}

pub async fn load_poll_source_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    connection_id: Uuid,
    restore_generation: Uuid,
    account: &str,
) -> Result<Option<GoPollSource>, sqlx::Error> {
    if !valid_account(account) {
        return Ok(None);
    }
    let row: Option<(Uuid, String, Uuid, Uuid, i64)> = sqlx::query_as(
        "select s.machine_id, s.account, s.profile_id, s.binding_revision, s.account_revision
           from go_profile_sources s
           join machines m on m.id=s.machine_id and m.owner_id=$1
           join go_account_revisions ar
             on ar.machine_id=s.machine_id and ar.account=s.account
            and ar.revision=s.account_revision
          where s.machine_id=$2 and s.account=$3 and s.connection_id=$4
            and s.restore_generation=$5
            and s.restore_generation=(select restore_generation from installation)
            and s.source_state='ready'",
    )
    .bind(owner_id)
    .bind(machine_id)
    .bind(account)
    .bind(connection_id)
    .bind(restore_generation)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(
        |(machine_id, account, profile_id, binding_revision, account_revision)| GoPollSource {
            machine_id,
            account,
            profile_id,
            binding_revision,
            account_revision,
        },
    ))
}

pub async fn load_sources_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    connection_id: Uuid,
    restore_generation: Uuid,
) -> Result<Vec<GoSourceDeclaration>, sqlx::Error> {
    let rows: Vec<SourceRow> = sqlx::query_as(
        "select s.machine_id, s.account, s.profile_id, s.binding_revision, s.source_state,
                    s.account_revision, s.connection_id, s.restore_generation, s.reported_at
               from go_profile_sources s
               join machines m on m.id=s.machine_id and m.owner_id=$1
               join go_account_revisions ar
                 on ar.machine_id=s.machine_id and ar.account=s.account
                and ar.revision=s.account_revision
              where s.machine_id=$2 and s.connection_id=$3 and s.restore_generation=$4
                and s.restore_generation=(select restore_generation from installation)
              order by s.account",
    )
    .bind(owner_id)
    .bind(machine_id)
    .bind(connection_id)
    .bind(restore_generation)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(
            |(
                machine_id,
                account,
                profile_id,
                binding_revision,
                state,
                account_revision,
                connection_id,
                restore_generation,
                reported_at,
            )| {
                Some(GoSourceDeclaration {
                    machine_id,
                    account,
                    profile_id,
                    binding_revision,
                    source_state: SourceState::parse(&state)?,
                    account_revision,
                    connection_id,
                    restore_generation,
                    reported_at,
                })
            },
        )
        .collect())
}

pub async fn load_source_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    connection_id: Uuid,
    restore_generation: Uuid,
    account: &str,
) -> Result<Option<GoSourceDeclaration>, sqlx::Error> {
    if !valid_account(account) {
        return Ok(None);
    }
    let row: Option<SourceRow> = sqlx::query_as(
        "select s.machine_id, s.account, s.profile_id, s.binding_revision, s.source_state,
                    s.account_revision, s.connection_id, s.restore_generation, s.reported_at
               from go_profile_sources s
               join machines m on m.id=s.machine_id and m.owner_id=$1
               join go_account_revisions ar
                 on ar.machine_id=s.machine_id and ar.account=s.account
                and ar.revision=s.account_revision
              where s.machine_id=$2 and s.account=$3 and s.connection_id=$4
                and s.restore_generation=$5
                and s.restore_generation=(select restore_generation from installation)",
    )
    .bind(owner_id)
    .bind(machine_id)
    .bind(account)
    .bind(connection_id)
    .bind(restore_generation)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.and_then(
        |(
            machine_id,
            account,
            profile_id,
            binding_revision,
            state,
            account_revision,
            connection_id,
            restore_generation,
            reported_at,
        )| {
            Some(GoSourceDeclaration {
                machine_id,
                account,
                profile_id,
                binding_revision,
                source_state: SourceState::parse(&state)?,
                account_revision,
                connection_id,
                restore_generation,
                reported_at,
            })
        },
    ))
}

/// Описательный кандидат запуска: нативные и v1-источник закрепления раздельно.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeCatalogCandidate {
    pub profile_name: String,
    pub harness: String,
    pub native_profile_id: Uuid,
    pub native_revision: Uuid,
    pub usage_source: String,
    pub source_profile_id: Uuid,
    pub source_binding_revision: Uuid,
    pub account_revision: i64,
    pub models: Vec<GoLaunchModel>,
}

async fn current_owner_and_restore_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    restore_generation: Uuid,
) -> Result<bool, sqlx::Error> {
    let owner: Option<Uuid> = sqlx::query_scalar("select owner_id from machines where id=$1")
        .bind(machine_id)
        .fetch_optional(&mut *conn)
        .await?;
    if owner != Some(owner_id) {
        return Ok(false);
    }
    let current = load_installation_restore_generation_in_tx(&mut *conn).await?;
    Ok(current == Some(restore_generation))
}

/// Прочитать проверенный типизированный снимок нативного каталога ровно для
/// живого согласованного управляющего соединения и текущих владельца и
/// поколения восстановления. Явный пустой снимок остаётся `Some(empty)`;
/// отсутствие, негодность, несогласованность или ожидание отчёта — `None`.
pub async fn load_current_native_catalog_in_tx(
    conn: &mut PgConnection,
    registry: &Registry,
    owner_id: Uuid,
    machine_id: Uuid,
    connection_id: Uuid,
    restore_generation: Uuid,
) -> Result<Option<GoNativeCatalog>, sqlx::Error> {
    let Some(before) =
        registry.native_catalog_snapshot(owner_id, machine_id, connection_id, restore_generation)
    else {
        return Ok(None);
    };
    if !current_owner_and_restore_in_tx(&mut *conn, owner_id, machine_id, restore_generation)
        .await?
    {
        return Ok(None);
    }
    let Some(after) =
        registry.native_catalog_snapshot(owner_id, machine_id, connection_id, restore_generation)
    else {
        return Ok(None);
    };
    if after.report_generation != before.report_generation
        || after.incarnation != before.incarnation
        || !canterlot_proto::go_native_catalog::valid_native_catalog(&after.catalog)
    {
        return Ok(None);
    }
    Ok(Some(after.catalog))
}

/// Разрешить один профиль нативного снимка в описательного кандидата: только
/// при готовности и нативного профиля, и его источника v1 из того же живого
/// отчёта. Возвращает также регистрационный ключ серверного воплощения
/// соединения, чтобы предпросмотр не путал повторно присланный UUID с прежним
/// соединением. Идентификаторы и ревизии native и source раздельны, без подмены
/// равенства v1, прав запуска или оплаты.
pub async fn resolve_native_candidate_in_tx(
    conn: &mut PgConnection,
    registry: &Registry,
    owner_id: Uuid,
    machine_id: Uuid,
    connection_id: Uuid,
    restore_generation: Uuid,
    profile_name: &str,
) -> Result<Option<NativeCatalogCandidate>, sqlx::Error> {
    Ok(resolve_native_candidate_with_incarnation_in_tx(
        conn,
        registry,
        owner_id,
        machine_id,
        connection_id,
        restore_generation,
        profile_name,
    )
    .await?
    .map(|(candidate, _)| candidate))
}

/// То же разрешение с точным серверным воплощением соединения (регистрационным
/// ключом реестра), согласованным с обоими снимками вокруг SQL-проверок.
pub(crate) async fn resolve_native_candidate_with_incarnation_in_tx(
    conn: &mut PgConnection,
    registry: &Registry,
    owner_id: Uuid,
    machine_id: Uuid,
    connection_id: Uuid,
    restore_generation: Uuid,
    profile_name: &str,
) -> Result<Option<(NativeCatalogCandidate, Uuid)>, sqlx::Error> {
    let Some(before) =
        registry.native_catalog_snapshot(owner_id, machine_id, connection_id, restore_generation)
    else {
        return Ok(None);
    };
    if !canterlot_proto::go_native_catalog::valid_native_catalog(&before.catalog) {
        return Ok(None);
    }
    let Some(entry) = before
        .catalog
        .entries
        .iter()
        .find(|entry| entry.profile_name == profile_name)
        .cloned()
    else {
        return Ok(None);
    };
    if GoCatalogState::try_from(entry.catalog_state).ok() != Some(GoCatalogState::Ready) {
        return Ok(None);
    }
    if !current_owner_and_restore_in_tx(&mut *conn, owner_id, machine_id, restore_generation)
        .await?
    {
        return Ok(None);
    }
    let Some(source) = load_source_in_tx(
        &mut *conn,
        owner_id,
        machine_id,
        connection_id,
        restore_generation,
        &entry.usage_source,
    )
    .await?
    else {
        return Ok(None);
    };
    if source.source_state != SourceState::Ready {
        return Ok(None);
    }
    // Транзакция вызывающего могла начаться до последнего отчёта: источник в
    // её SQL-снимке обязан совпасть с действующей записью того же отчёта,
    // включая ревизию аккаунта (поворот A→B→A не проходит по старым меткам).
    let Some(effective_source) = before
        .sources
        .iter()
        .find(|known| known.account == entry.usage_source)
    else {
        return Ok(None);
    };
    if effective_source.source_state != SourceState::Ready
        || effective_source.account != source.account
        || effective_source.profile_id != source.profile_id
        || effective_source.binding_revision != source.binding_revision
        || effective_source.account_revision != source.account_revision
    {
        return Ok(None);
    }
    if !current_owner_and_restore_in_tx(&mut *conn, owner_id, machine_id, restore_generation)
        .await?
    {
        return Ok(None);
    }
    let Some(after) =
        registry.native_catalog_snapshot(owner_id, machine_id, connection_id, restore_generation)
    else {
        return Ok(None);
    };
    if after.report_generation != before.report_generation
        || after.incarnation != before.incarnation
        || after.sources != before.sources
    {
        return Ok(None);
    }
    let Some(after_entry) = after
        .catalog
        .entries
        .iter()
        .find(|entry| entry.profile_name == profile_name)
    else {
        return Ok(None);
    };
    if after_entry != &entry {
        return Ok(None);
    }
    if !canterlot_proto::go_declarations::canonical_uuid(&entry.native_profile_id)
        || !canterlot_proto::go_declarations::canonical_uuid(&entry.native_revision)
    {
        return Ok(None);
    }
    let (Ok(native_profile_id), Ok(native_revision)) = (
        Uuid::parse_str(&entry.native_profile_id),
        Uuid::parse_str(&entry.native_revision),
    ) else {
        return Ok(None);
    };
    Ok(Some((
        NativeCatalogCandidate {
            profile_name: entry.profile_name,
            harness: entry.harness,
            native_profile_id,
            native_revision,
            usage_source: entry.usage_source,
            source_profile_id: source.profile_id,
            source_binding_revision: source.binding_revision,
            account_revision: source.account_revision,
            models: entry
                .models
                .iter()
                .map(|model| GoLaunchModel {
                    model: model.model.clone(),
                    efforts: model.efforts.clone(),
                    default_effort: model.default_effort.clone(),
                })
                .collect(),
        },
        before.incarnation,
    )))
}

#[derive(sqlx::FromRow)]
struct LaunchRow {
    machine_id: Uuid,
    harness: String,
    account: String,
    profile_id: Uuid,
    binding_revision: Uuid,
    account_revision: i64,
    catalog_generation: i64,
    catalog_state: String,
    connection_id: Uuid,
    restore_generation: Uuid,
    reported_at: DateTime<Utc>,
    model_details: serde_json::Value,
}

fn launch_set_from_row(row: LaunchRow) -> Option<GoLaunchSet> {
    let LaunchRow {
        machine_id,
        harness,
        account,
        profile_id,
        binding_revision,
        account_revision,
        catalog_generation,
        catalog_state,
        connection_id,
        restore_generation,
        reported_at,
        model_details,
    } = row;
    let catalog_state = CatalogState::parse(&catalog_state)?;
    let model_details: Vec<GoLaunchModel> = serde_json::from_value(model_details).ok()?;
    if catalog_state != CatalogState::Ready || model_details.is_empty() {
        return None;
    }
    let models = model_details
        .iter()
        .map(|detail| detail.model.clone())
        .collect();
    Some(GoLaunchSet {
        machine_id,
        harness,
        account,
        profile_id,
        binding_revision,
        account_revision,
        catalog_generation,
        catalog_state,
        models,
        model_details,
        connection_id,
        restore_generation,
        reported_at,
    })
}

// Один запрос забирает и закрепление, и точный список моделей одним снимком:
// при READ COMMITTED отдельный второй SELECT мог бы увидеть уже новую замену.
const LAUNCH_SELECT: &str = "select l.machine_id, l.harness, l.account, l.profile_id,
        l.binding_revision, s.account_revision, l.catalog_generation, l.catalog_state,
        l.connection_id, l.restore_generation, l.reported_at,
        coalesce(
          (
            select jsonb_agg(
                     jsonb_build_object(
                       'model', gm.model,
                       'efforts', gm.efforts,
                       'default_effort', gm.default_effort
                     ) order by gm.model
                   )
              from go_launch_models gm
             where gm.machine_id=l.machine_id and gm.harness=l.harness
               and gm.account=l.account
          ),
          '[]'::jsonb
        ) as model_details
   from go_launch_declarations l
   join machines m on m.id=l.machine_id and m.owner_id=$1
   join go_profile_sources s
     on s.machine_id=l.machine_id and s.account=l.account
    and s.profile_id=l.profile_id and s.binding_revision=l.binding_revision
   join go_account_revisions ar
     on ar.machine_id=s.machine_id and ar.account=s.account
    and ar.revision=s.account_revision
   join go_catalog_generations cg
     on cg.machine_id=l.machine_id and cg.harness=l.harness
    and cg.account=l.account and cg.generation=l.catalog_generation
  where l.machine_id=$2 and l.connection_id=$3 and s.connection_id=$3
    and l.restore_generation=$4 and s.restore_generation=$4
    and l.restore_generation=(select restore_generation from installation)
    and l.catalog_state='ready' and s.source_state='ready'";

pub async fn load_launch_sets_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    connection_id: Uuid,
    restore_generation: Uuid,
) -> Result<Vec<GoLaunchSet>, sqlx::Error> {
    let sql = format!("{LAUNCH_SELECT} order by l.harness, l.account");
    let rows: Vec<LaunchRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(owner_id)
        .bind(machine_id)
        .bind(connection_id)
        .bind(restore_generation)
        .fetch_all(&mut *conn)
        .await?;
    Ok(rows.into_iter().filter_map(launch_set_from_row).collect())
}

pub async fn load_launch_set_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    connection_id: Uuid,
    restore_generation: Uuid,
    harness: &str,
    account: &str,
) -> Result<Option<GoLaunchSet>, sqlx::Error> {
    if !matches!(harness, "pi" | "opencode") || !valid_account(account) {
        return Ok(None);
    }
    let sql = format!("{LAUNCH_SELECT} and l.harness=$5 and l.account=$6");
    let row: Option<LaunchRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(owner_id)
        .bind(machine_id)
        .bind(connection_id)
        .bind(restore_generation)
        .bind(harness)
        .bind(account)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(row.and_then(launch_set_from_row))
}

#[cfg(test)]
mod tests;
